//! Derived, time-independent task state. Recomputed after every mutation for the
//! affected project subtrees (or everything after sync / tag-status changes).
//!
//! Availability at query time is then a cheap indexed predicate:
//!   d_done = 0 AND d_blocked = 0 AND (d_defer IS NULL OR d_defer <= :now)

use rusqlite::{params, Connection};
use std::collections::{HashMap, HashSet};

pub enum Scope {
    All,
    /// Task ids whose root subtrees must be recomputed.
    Tasks(Vec<String>),
}

struct Node {
    rid: i64,
    id: String,
    parent: Option<String>,
    folder: Option<String>,
    is_project: bool,
    rank: i64,
    defer: Option<i64>,
    due: Option<i64>,
    completed: bool,
    dropped: bool,
    flagged: bool,
    seq: bool,
    singleton: bool,
    pstatus: Option<String>,
    cur: (Option<String>, Option<i64>, Option<i64>, bool, bool, bool, i64, i64, i64, String),
}

const SELECT: &str = "SELECT rid,id,parent,folder,is_project,rank,defer,due,completed IS NOT NULL,dropped IS NOT NULL,flagged,seq,singleton,pstatus,d_project,d_defer,d_due,d_flagged,d_blocked,d_done,d_children,d_open_children,d_depth,d_sort FROM task";

fn read_nodes(conn: &Connection, sql: &str, p: &[&dyn rusqlite::ToSql]) -> rusqlite::Result<Vec<Node>> {
    let mut st = conn.prepare_cached(sql)?;
    let rows = st.query_map(p, |r| {
        Ok(Node {
            rid: r.get(0)?,
            id: r.get(1)?,
            parent: r.get(2)?,
            folder: r.get(3)?,
            is_project: r.get(4)?,
            rank: r.get(5)?,
            defer: r.get(6)?,
            due: r.get(7)?,
            completed: r.get(8)?,
            dropped: r.get(9)?,
            flagged: r.get(10)?,
            seq: r.get(11)?,
            singleton: r.get(12)?,
            pstatus: r.get(13)?,
            cur: (
                r.get(14)?, r.get(15)?, r.get(16)?, r.get(17)?, r.get(18)?, r.get(19)?,
                r.get(20)?, r.get(21)?, r.get(22)?, r.get(23)?,
            ),
        })
    })?;
    rows.collect()
}

fn folder_dropped<'a>(folders: &'a HashMap<String, (Option<String>, bool)>, mut f: Option<&'a str>) -> bool {
    for _ in 0..64 {
        let Some(id) = f else { return false };
        match folders.get(id) {
            Some((_, true)) => return true,
            Some((p, false)) => f = p.as_deref(),
            None => return false,
        }
    }
    false
}

/// Sort key segment: rank mapped to a fixed-width, order-preserving hex string.
fn rank_key(rank: i64, out: &mut String) {
    use std::fmt::Write;
    let _ = write!(out, "{:016x}", (rank as u64) ^ (1u64 << 63));
}

pub fn derive(conn: &Connection, scope: Scope) -> rusqlite::Result<usize> {
    let nodes = match scope {
        Scope::All => read_nodes(conn, SELECT, &[])?,
        Scope::Tasks(mut ids) => {
            if ids.is_empty() {
                return Ok(0);
            }
            // Items waiting on these (planning.rs links) may be unblocked or blocked now.
            for d in crate::planning::dependents(conn, &ids).unwrap_or_default() {
                if !ids.contains(&d) {
                    ids.push(d);
                }
            }
            // Find each root by walking up, then pull the full subtrees.
            let mut roots = HashSet::new();
            let mut up = conn.prepare_cached(
                "WITH RECURSIVE a(id,parent) AS (SELECT id,parent FROM task WHERE id=?1 \
                 UNION ALL SELECT t.id,t.parent FROM task t JOIN a ON t.id=a.parent) \
                 SELECT id FROM a WHERE parent IS NULL",
            )?;
            for id in &ids {
                if let Some(r) = up.query_row([id], |r| r.get::<_, String>(0)).ok() {
                    roots.insert(r);
                }
            }
            drop(up);
            let mut all = Vec::new();
            for root in roots {
                let sql = format!(
                    "WITH RECURSIVE s(id) AS (SELECT ?1 UNION ALL SELECT t.id FROM task t JOIN s ON t.parent=s.id) \
                     {SELECT} WHERE id IN (SELECT id FROM s)"
                );
                all.extend(read_nodes(conn, &sql, &[&root])?);
            }
            all
        }
    };
    if nodes.is_empty() {
        return Ok(0);
    }

    // Folder drop state (ancestor-inclusive).
    let mut folders: HashMap<String, (Option<String>, bool)> = HashMap::new();
    {
        let mut st = conn.prepare_cached("SELECT id,parent,dropped IS NOT NULL FROM folder")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?)))? {
            let (id, p, d) = r?;
            folders.insert(id, (p, d));
        }
    }
    // Tasks blocked by an on-hold/dropped tag.
    let mut tag_blocked: HashSet<String> = HashSet::new();
    {
        let mut st = conn.prepare_cached(
            "WITH RECURSIVE h(id) AS (SELECT id FROM tag WHERE status!='active' \
             UNION SELECT t.id FROM tag t JOIN h ON t.parent=h.id) \
             SELECT DISTINCT task FROM task_tag WHERE tag IN (SELECT id FROM h)",
        )?;
        for r in st.query_map([], |r| r.get::<_, String>(0))? {
            tag_blocked.insert(r?);
        }
    }
    // …and tasks waiting on something unfinished (planning.rs).
    tag_blocked.extend(crate::planning::blocked(conn)?);

    let idx: HashMap<&str, usize> = nodes.iter().enumerate().map(|(i, n)| (n.id.as_str(), i)).collect();
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    let mut roots = Vec::new();
    for (i, n) in nodes.iter().enumerate() {
        match n.parent.as_deref().and_then(|p| idx.get(p)) {
            Some(&p) => children[p].push(i),
            None => roots.push(i),
        }
    }
    for c in children.iter_mut() {
        c.sort_by_key(|&i| (nodes[i].rank, i));
    }

    #[derive(Clone)]
    struct Ctx {
        project: Option<usize>,
        defer: Option<i64>,
        due: Option<i64>,
        flagged: bool,
        blocked: bool,
        done: bool,
        depth: i64,
        sort: String,
        seq: bool,
    }
    type Out = (Option<String>, Option<i64>, Option<i64>, bool, bool, bool, i64, i64, i64, String);
    let mut out: Vec<Option<Out>> = vec![None; nodes.len()];

    // Iterative DFS (deep trees must not blow the wasm stack).
    let mut stack: Vec<(usize, Ctx, bool)> = Vec::new();
    for &r in roots.iter().rev() {
        stack.push((
            r,
            Ctx {
                project: None, defer: None, due: None, flagged: false, blocked: false,
                done: false, depth: 0, sort: String::new(), seq: false,
            },
            false,
        ));
    }
    while let Some((i, ctx, seq_blocked)) = stack.pop() {
        let n = &nodes[i];
        let mut c = ctx.clone();
        let mut done = c.done || n.completed || n.dropped;
        let mut blocked = c.blocked || seq_blocked || tag_blocked.contains(&n.id);
        if n.is_project {
            c.project = Some(i);
            match n.pstatus.as_deref() {
                Some("done") | Some("dropped") => done = true,
                Some("inactive") | Some("onhold") => blocked = true,
                _ => {}
            }
            if folder_dropped(&folders, n.folder.as_deref()) {
                done = true;
            }
        }
        let defer = match (c.defer, n.defer) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let due = match (c.due, n.due) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let flagged = c.flagged || n.flagged;
        let mut sort = c.sort.clone();
        rank_key(n.rank, &mut sort);
        let kids = &children[i];
        let open_kids = kids.iter().filter(|&&k| !(nodes[k].completed || nodes[k].dropped)).count() as i64;
        out[i] = Some((
            c.project.map(|p| nodes[p].id.clone()),
            defer,
            due,
            flagged,
            blocked,
            done,
            kids.len() as i64,
            open_kids,
            c.depth,
            sort.clone(),
        ));
        let child_seq = n.seq && !(n.is_project && n.singleton);
        let child_ctx = Ctx {
            project: c.project,
            defer,
            due,
            flagged,
            blocked,
            done,
            depth: c.depth + 1,
            sort,
            seq: child_seq,
        };
        // In a sequential container only the first incomplete child is unblocked.
        let mut first_open_seen = false;
        let mut push = Vec::with_capacity(kids.len());
        for &k in kids {
            let kd = nodes[k].completed || nodes[k].dropped;
            let sb = child_ctx.seq && !kd && first_open_seen;
            if child_ctx.seq && !kd {
                first_open_seen = true;
            }
            push.push((k, child_ctx.clone(), sb));
        }
        for p in push.into_iter().rev() {
            stack.push(p);
        }
    }

    let mut upd = conn.prepare_cached(
        "UPDATE task SET d_project=?2,d_defer=?3,d_due=?4,d_flagged=?5,d_blocked=?6,d_done=?7,\
         d_children=?8,d_open_children=?9,d_depth=?10,d_sort=?11 WHERE rid=?1",
    )?;
    let mut changed = 0;
    for (i, n) in nodes.iter().enumerate() {
        if let Some(o) = &out[i] {
            if *o != n.cur {
                upd.execute(params![n.rid, o.0, o.1, o.2, o.3, o.4, o.5, o.6, o.7, o.8, o.9])?;
                changed += 1;
            }
        }
    }
    Ok(changed)
}
