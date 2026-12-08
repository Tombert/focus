//! Timeline and Monte Carlo forecasts, from OmniFocus's own semantics.
//!
//! The model: you're one person working through all remaining actions of active projects (and
//! the Inbox). Sequential projects and groups mean each step waits for the one before it;
//! parallel and single-action lists don't. "Waits on" links (planning.rs) add more. An action
//! can't start before its defer date or its planned date; its duration is its estimate (30
//! minutes if it has none). Work happens inside work hours on work days, minus timed calendar
//! events. Among the actions that can start, the earliest due goes first, then flagged, then
//! outline order, and an action can spill over into the next free time.
//!
//! The timeline is that schedule with likely durations. The Monte Carlo runs it many times
//! with random durations: from the item's range (planning.rs) when it has one, else from how
//! long timed work has really taken compared to its estimates (once there are 10 timed
//! actions), else from a default right-skewed range (0.8× to 2× the estimate). The result is
//! finish dates at 50/85/95% confidence, the chance of meeting due dates, and which
//! uncertain actions move a project's finish the most.

use crate::ops::{e, R};
use chrono::{Datelike, Duration, Local, NaiveDate, TimeZone};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

pub const MIN: i64 = 60_000;
const HORIZON_DAYS: i64 = 730;
pub const BEYOND: i64 = i64::MAX;
const DEFAULT_EST: i64 = 30;
pub const INBOX: &str = "__inbox";

pub struct Node {
    pub id: String,
    pub name: String,
    pub parent: Option<String>,
    pub project: String,
    pub is_project: bool,
    pub leaf: bool,
    pub seq: bool,
    pub due: Option<i64>,
    pub flagged: bool,
    pub likely: i64, // minutes
    pub lo: Option<i64>,
    pub hi: Option<i64>,
    pub has_est: bool,
    pub after: Vec<String>,
    pub children: Vec<usize>,
    pub planned: Option<i64>,
}

/// Result of a forecast over all remaining work.
pub struct Sim {
    pub nodes: Vec<Node>,
    pub idx: HashMap<String, usize>,
    /// Likely schedule per node (leaves; groups roll up): (start, finish).
    pub span: Vec<(i64, i64)>,
    /// Sensitivity of each leaf's project finish to its duration (correlation, 0..1).
    pub sens: Vec<f64>,
    /// Per project id: sorted finish samples, and how many samples met every due date.
    pub proj: HashMap<String, (Vec<i64>, usize)>,
    pub all_done: Vec<i64>,
    pub samples: usize,
    pub factor: f64,
    pub timed: usize,
    pub stuck: Vec<String>,
    pub now: i64,
    pub work: (i64, i64, String),
    pub leaves: usize,
}

fn setting_i64(conn: &Connection, k: &str, d: i64) -> i64 {
    conn.query_row("SELECT v FROM settings WHERE k=?1", [k], |r| r.get::<_, String>(0))
        .ok()
        .and_then(|v| serde_json::from_str::<Value>(&v).ok())
        .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
        .unwrap_or(d)
}

pub fn work_settings(conn: &Connection) -> (i64, i64, String) {
    let s = setting_i64(conn, "plan.start", 9).clamp(0, 23);
    let en = setting_i64(conn, "plan.end", 18).clamp(s + 1, 24);
    let days: String = conn
        .query_row("SELECT v FROM settings WHERE k='plan.days'", [], |r| r.get::<_, String>(0))
        .ok()
        .and_then(|v| serde_json::from_str::<Value>(&v).ok())
        .and_then(|v| v.as_str().map(String::from).or_else(|| v.as_i64().map(|n| n.to_string())))
        .filter(|d| !d.is_empty() && d.bytes().all(|b| (b'1'..=b'7').contains(&b)))
        .unwrap_or_else(|| "12345".into());
    (s, en, days)
}

fn local_ms(d: NaiveDate, mins: i64) -> i64 {
    let d2 = d + Duration::days(mins.div_euclid(1440));
    let m = mins.rem_euclid(1440);
    Local
        .from_local_datetime(&d2.and_hms_opt((m / 60) as u32, (m % 60) as u32, 0).unwrap())
        .earliest()
        .map(|x| x.timestamp_millis())
        .unwrap_or(0)
}

/// Free working time from `now`: work hours on work days, minus timed calendar events.
pub fn free_time(conn: &Connection, now: i64, work: &(i64, i64, String)) -> R<Vec<(i64, i64)>> {
    let today = Local.timestamp_millis_opt(now).single().ok_or("bad time")?.date_naive();
    let end = local_ms(today + Duration::days(HORIZON_DAYS), 0);
    let mut busy: Vec<(i64, i64)> = {
        let mut st = conn
            .prepare_cached(
                "SELECT e.start, e.end FROM cal_event e JOIN calendar c ON c.id=e.cal
                 WHERE c.visible=1 AND e.all_day=0 AND e.end>?1 AND e.start<?2 AND e.end>e.start ORDER BY e.start",
            )
            .map_err(e)?;
        let v = st.query_map([now, end], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
        v
    };
    busy.sort();
    let mut out = Vec::new();
    let mut bi = 0;
    for d in 0..HORIZON_DAYS {
        let date = today + Duration::days(d);
        let wd = date.weekday().number_from_monday();
        if !work.2.contains(char::from(b'0' + wd as u8)) {
            continue;
        }
        let (mut s, e) = (local_ms(date, work.0 * 60).max(now), local_ms(date, work.1 * 60));
        if e <= s {
            continue;
        }
        while bi < busy.len() && busy[bi].1 <= s {
            bi += 1;
        }
        let mut j = bi;
        while j < busy.len() && busy[j].0 < e {
            let (bs, be) = busy[j];
            if bs > s {
                out.push((s, bs.min(e)));
            }
            s = s.max(be);
            if s >= e {
                break;
            }
            j += 1;
        }
        if s < e {
            out.push((s, e));
        }
    }
    Ok(out)
}

/// The scheduling problem, prepared once for all samples.
pub struct Model {
    leaves: Vec<usize>, // node index per leaf slot
    earliest: Vec<i64>,
    prio: Vec<u32>,
    preds: Vec<u32>,
    succ: Vec<Vec<u32>>,
    free: Vec<(i64, i64)>,
    now: i64,
}

/// Schedule once. `dur` in ms per leaf slot; fills (start, finish). Single worker: list scheduling.
fn run(m: &Model, dur: &[i64], out: &mut [(i64, i64)]) {
    let n = m.leaves.len();
    for o in out.iter_mut() {
        *o = (BEYOND, BEYOND);
    }
    let mut indeg = m.preds.clone();
    let mut ready_at = m.earliest.clone();
    let mut waiting: BinaryHeap<Reverse<(i64, u32, u32)>> = BinaryHeap::new();
    let mut avail: BinaryHeap<Reverse<(u32, u32)>> = BinaryHeap::new();
    for i in 0..n {
        if indeg[i] == 0 {
            waiting.push(Reverse((ready_at[i], m.prio[i], i as u32)));
        }
    }
    let (mut cursor, mut ip) = (m.now, 0usize);
    let free = &m.free;
    loop {
        while let Some(Reverse((t, p, i))) = waiting.peek().copied() {
            if t > cursor {
                break;
            }
            waiting.pop();
            avail.push(Reverse((p, i)));
        }
        let Some(Reverse((_, i))) = avail.pop() else {
            match waiting.peek() {
                Some(Reverse((t, _, _))) => {
                    cursor = *t;
                    continue;
                }
                None => break,
            }
        };
        let i = i as usize;
        while ip < free.len() && free[ip].1 <= cursor {
            ip += 1;
        }
        if ip >= free.len() {
            break; // past the horizon: the rest stays BEYOND
        }
        let start = cursor.max(free[ip].0);
        let (mut t, mut left, mut j) = (start, dur[i], ip);
        let mut beyond = false;
        while left > 0 {
            let room = free[j].1 - t;
            if left <= room {
                t += left;
                left = 0;
            } else {
                left -= room;
                j += 1;
                if j >= free.len() {
                    beyond = true;
                    break;
                }
                t = free[j].0;
            }
        }
        if beyond {
            break;
        }
        out[i] = (start, t);
        cursor = t;
        ip = j;
        for &s in &m.succ[i] {
            let s = s as usize;
            ready_at[s] = ready_at[s].max(t);
            indeg[s] -= 1;
            if indeg[s] == 0 {
                waiting.push(Reverse((ready_at[s], m.prio[s], s as u32)));
            }
        }
    }
}

/// Small, fast, deterministic RNG (SplitMix64): the same data gives the same forecast.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn triangular(r: &mut Rng, a: f64, m: f64, b: f64) -> f64 {
    if b <= a {
        return a;
    }
    let m = m.clamp(a, b);
    let u = r.unit();
    let c = (m - a) / (b - a);
    if u < c {
        a + (u * (b - a) * (m - a)).sqrt()
    } else {
        b - ((1.0 - u) * (b - a) * (b - m)).sqrt()
    }
}

fn load(conn: &Connection) -> R<Vec<Node>> {
    let mut st = conn
        .prepare(
            "SELECT t.id, t.name, t.parent, COALESCE(t.d_project, CASE WHEN t.is_project=1 THEN t.id END), t.is_project,
                    t.d_open_children, t.seq, t.singleton, t.d_due, t.d_flagged, t.est, p.spec, t.planned, t.inbox
             FROM task t LEFT JOIN task pr ON pr.id = COALESCE(t.d_project, CASE WHEN t.is_project=1 THEN t.id END)
             LEFT JOIN task_plan p ON p.task=t.id
             WHERE t.d_done=0 AND (pr.id IS NULL OR COALESCE(pr.pstatus,'active')='active')
             ORDER BY t.d_sort",
        )
        .map_err(e)?;
    let rows = st
        .query_map([], |r| {
            let spec: Option<String> = r.get(11)?;
            let spec: Value = spec.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null);
            let is_project: bool = r.get(4)?;
            let open_kids: i64 = r.get(5)?;
            let est: Option<i64> = r.get(10)?;
            let project: Option<String> = r.get(3)?;
            Ok(Node {
                id: r.get(0)?,
                name: r.get(1)?,
                parent: r.get(2)?,
                project: project.unwrap_or_else(|| INBOX.to_string()),
                is_project,
                leaf: !is_project && open_kids == 0,
                seq: r.get::<_, bool>(6)? && !r.get::<_, bool>(7)?,
                due: r.get(8)?,
                flagged: r.get(9)?,
                likely: est.filter(|m| *m >= 0).unwrap_or(DEFAULT_EST),
                has_est: est.is_some(),
                lo: spec.get("lo").and_then(|v| v.as_i64()),
                hi: spec.get("hi").and_then(|v| v.as_i64()),
                after: spec.get("after").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default(),
                children: Vec::new(),
                planned: r.get(12)?,
            })
        })
        .map_err(e)?;
    rows.collect::<Result<_, _>>().map_err(e)
}

/// Defer dates (effective) per node, read separately to keep `load` readable.
fn defers(conn: &Connection) -> R<HashMap<String, i64>> {
    let mut st = conn.prepare("SELECT id, d_defer FROM task WHERE d_done=0 AND d_defer IS NOT NULL").map_err(e)?;
    let v = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
    Ok(v)
}

/// The forecast in one go.
pub fn compute(conn: &Connection, now: i64, samples: usize) -> R<Sim> {
    let mut job = Job::start(conn, now, samples)?;
    job.step(samples);
    Ok(job.finish())
}

/// A forecast being worked out, a slice at a time: the Monte Carlo samples are independent, so
/// the worker can run some, answer whatever the page asked meanwhile, and carry on (Store::sim_step).
/// Slicing doesn't change the result: the RNG and the tallies carry over between slices.
pub struct Job {
    nodes: Vec<Node>,
    idx: HashMap<String, usize>,
    span: Vec<(i64, i64)>,
    stuck: Vec<String>,
    leaf_nodes: Vec<usize>,
    model: Model,
    factor: f64,
    ratios: Vec<f64>,
    projects: Vec<String>,
    leaf_p: Vec<usize>,
    finishes: Vec<Vec<i64>>,
    on_time: Vec<usize>,
    all_done: Vec<i64>,
    sx: Vec<f64>,
    sxx: Vec<f64>,
    sxy: Vec<f64>,
    sy: Vec<f64>,
    syy: Vec<f64>,
    horizon_end: i64,
    rng: Rng,
    dur: Vec<i64>,
    out: Vec<(i64, i64)>,
    done: usize,
    samples: usize,
    now: i64,
    work: (i64, i64, String),
}

impl Job {
pub fn start(conn: &Connection, now: i64, samples: usize) -> R<Job> {
    let mut nodes = load(conn)?;
    let idx: HashMap<String, usize> = nodes.iter().enumerate().map(|(i, n)| (n.id.clone(), i)).collect();
    for i in 0..nodes.len() {
        if let Some(p) = nodes[i].parent.clone().and_then(|p| idx.get(&p).copied()) {
            nodes[p].children.push(i);
        }
    }
    // Leaf slots in priority order.
    let mut leaf_nodes: Vec<usize> = (0..nodes.len()).filter(|&i| nodes[i].leaf).collect();
    let order: Vec<usize> = leaf_nodes.clone(); // outline order (d_sort)
    let outline: HashMap<usize, usize> = order.iter().enumerate().map(|(k, &i)| (i, k)).collect();
    leaf_nodes.sort_by_key(|&i| (nodes[i].due.unwrap_or(BEYOND), !nodes[i].flagged, outline[&i]));
    let slot: HashMap<usize, usize> = leaf_nodes.iter().enumerate().map(|(k, &i)| (i, k)).collect();
    let n = leaf_nodes.len();

    fn leaves_of(nodes: &[Node], i: usize, out: &mut Vec<usize>) {
        if nodes[i].leaf {
            out.push(i);
        }
        for &c in &nodes[i].children {
            leaves_of(nodes, c, out);
        }
    }
    let mut edges: HashSet<(usize, usize)> = HashSet::new();
    for i in 0..nodes.len() {
        if nodes[i].seq && nodes[i].children.len() > 1 {
            let kids = &nodes[i].children;
            for w in kids.windows(2) {
                let (mut a, mut b) = (Vec::new(), Vec::new());
                leaves_of(&nodes, w[0], &mut a);
                leaves_of(&nodes, w[1], &mut b);
                for &x in &a {
                    for &y in &b {
                        edges.insert((slot[&x], slot[&y]));
                    }
                }
            }
        }
        for t in &nodes[i].after {
            if let Some(&j) = idx.get(t) {
                let (mut a, mut b) = (Vec::new(), Vec::new());
                leaves_of(&nodes, j, &mut a);
                leaves_of(&nodes, i, &mut b);
                for &x in &a {
                    for &y in &b {
                        if x != y {
                            edges.insert((slot[&x], slot[&y]));
                        }
                    }
                }
            }
        }
    }
    let mut preds = vec![0u32; n];
    let mut succ = vec![Vec::new(); n];
    for &(a, b) in &edges {
        preds[b] += 1;
        succ[a].push(b as u32);
    }
    let defer = defers(conn)?;
    let earliest: Vec<i64> = leaf_nodes
        .iter()
        .map(|&i| {
            let nd = &nodes[i];
            let mut t = now;
            if let Some(&d) = defer.get(&nd.id) {
                t = t.max(d);
            }
            if let Some(p) = nd.planned {
                t = t.max(p);
            }
            t
        })
        .collect();
    let model_work = work_settings(conn);
    let model = Model {
        leaves: leaf_nodes.clone(),
        earliest,
        prio: (0..n as u32).collect(),
        preds,
        succ,
        free: free_time(conn, now, &model_work)?,
        now,
    };
    let (factor, ratios) = crate::planning::calibration(conn)?;

    // Likely schedule.
    let likely: Vec<i64> = leaf_nodes.iter().map(|&i| (nodes[i].likely as f64 * factor * MIN as f64) as i64).collect();
    let mut out = vec![(BEYOND, BEYOND); n];
    run(&model, &likely, &mut out);
    let mut span = vec![(BEYOND, BEYOND); nodes.len()];
    for (k, &i) in leaf_nodes.iter().enumerate() {
        span[i] = out[k];
    }
    // Groups and projects roll up their leaves (children come after parents in outline order).
    for i in (0..nodes.len()).rev() {
        if !nodes[i].leaf {
            let (mut s, mut f) = (BEYOND, i64::MIN);
            for &c in &nodes[i].children {
                s = s.min(span[c].0);
                f = f.max(span[c].1);
            }
            span[i] = if f == i64::MIN { (BEYOND, BEYOND) } else { (s, f) };
        }
    }
    let stuck: Vec<String> = if out.iter().any(|o| o.0 == BEYOND) {
        // Never became ready (a loop of links) vs. past the horizon.
        leaf_nodes.iter().enumerate().filter(|(k, _)| out[*k].0 == BEYOND).map(|(_, &i)| nodes[i].id.clone()).collect()
    } else {
        vec![]
    };

    // Monte Carlo.
    let projects: Vec<String> = {
        let mut seen = HashSet::new();
        leaf_nodes.iter().map(|&i| nodes[i].project.clone()).filter(|p| seen.insert(p.clone())).collect()
    };
    let pidx: HashMap<&str, usize> = projects.iter().enumerate().map(|(k, p)| (p.as_str(), k)).collect();
    let leaf_p: Vec<usize> = leaf_nodes.iter().map(|&i| pidx[nodes[i].project.as_str()]).collect();
    let finishes: Vec<Vec<i64>> = vec![Vec::with_capacity(samples); projects.len()];
    let on_time = vec![0usize; projects.len()];
    let all_done = Vec::with_capacity(samples);
    // Sensitivity accumulators: duration x vs project finish y (in hours).
    let (sx, sxx, sxy) = (vec![0f64; n], vec![0f64; n], vec![0f64; n]);
    let (sy, syy) = (vec![0f64; projects.len()], vec![0f64; projects.len()]);
    let horizon_end = model.free.last().map(|x| x.1).unwrap_or(now);
    Ok(Job {
        nodes, idx, span, stuck, leaf_nodes, model, factor, ratios, projects, leaf_p, finishes, on_time, all_done,
        sx, sxx, sxy, sy, syy, horizon_end, rng: Rng(0x5EED_F0C5), dur: vec![0i64; n], out, done: 0, samples, now, work: model_work,
    })
}

    pub fn is_done(&self) -> bool {
        self.done >= self.samples
    }

    /// Run up to `max` more samples.
    pub fn step(&mut self, max: usize) {
        let use_ratios = self.ratios.len() >= 10;
        let (nodes, leaf_nodes, factor, now) = (&self.nodes, &self.leaf_nodes, self.factor, self.now);
        let n = leaf_nodes.len();
        let np = self.projects.len();
        let todo = max.min(self.samples - self.done.min(self.samples));
        for _ in 0..todo {
            for (k, &i) in leaf_nodes.iter().enumerate() {
                let nd = &nodes[i];
                let m = nd.likely as f64;
                let minutes = match (nd.lo, nd.hi) {
                    (lo, hi) if lo.is_some() || hi.is_some() => {
                        let lo = lo.map(|v| v as f64).unwrap_or(m.min(hi.unwrap_or(0) as f64));
                        let hi = hi.map(|v| v as f64).unwrap_or(m.max(lo));
                        triangular(&mut self.rng, lo, m, hi) * factor
                    }
                    _ if use_ratios => m * self.ratios[(self.rng.next() % self.ratios.len() as u64) as usize],
                    _ => m * triangular(&mut self.rng, 0.8, 1.0, 2.0) * factor,
                };
                self.dur[k] = (minutes * MIN as f64) as i64;
            }
            run(&self.model, &self.dur, &mut self.out);
            let mut pf = vec![i64::MIN; np];
            let mut ok = vec![true; np];
            let mut last = i64::MIN;
            for (k, &i) in leaf_nodes.iter().enumerate() {
                let f = self.out[k].1;
                let p = self.leaf_p[k];
                pf[p] = pf[p].max(f);
                last = last.max(f);
                if nodes[i].due.is_some_and(|d| f > d) {
                    ok[p] = false;
                }
            }
            self.all_done.push(last);
            for p in 0..np {
                self.finishes[p].push(pf[p]);
                if ok[p] {
                    self.on_time[p] += 1;
                }
                let y = (pf[p].min(self.horizon_end) - now) as f64 / 3_600_000.0;
                self.sy[p] += y;
                self.syy[p] += y * y;
            }
            for k in 0..n {
                let x = self.dur[k] as f64 / 3_600_000.0;
                let y = (pf[self.leaf_p[k]].min(self.horizon_end) - now) as f64 / 3_600_000.0;
                self.sx[k] += x;
                self.sxx[k] += x * x;
                self.sxy[k] += x * y;
            }
        }
        self.done += todo;
    }

    /// The forecast from the samples run so far (all of them, once `is_done`).
    pub fn finish(self) -> Sim {
        let Job { nodes, idx, span, stuck, leaf_nodes, factor, ratios, projects, leaf_p, finishes, on_time, mut all_done, sx, sxx, sxy, sy, syy, done, now, work, .. } = self;
        let n = leaf_nodes.len();
        let samples = done;
        let s = samples.max(1) as f64;
        let mut sens = vec![0f64; nodes.len()];
        for k in 0..n {
            let p = leaf_p[k];
            let cov = sxy[k] / s - (sx[k] / s) * (sy[p] / s);
            let vx = sxx[k] / s - (sx[k] / s).powi(2);
            let vy = syy[p] / s - (sy[p] / s).powi(2);
            if vx > 1e-12 && vy > 1e-12 {
                sens[leaf_nodes[k]] = (cov / (vx.sqrt() * vy.sqrt())).clamp(0.0, 1.0);
            }
        }
        let mut proj = HashMap::new();
        for (p, mut f) in finishes.into_iter().enumerate() {
            f.sort_unstable();
            proj.insert(projects[p].clone(), (f, on_time[p]));
        }
        all_done.sort_unstable();
        Sim { leaves: n, nodes, idx, span, sens, proj, all_done, samples, factor, timed: ratios.len(), stuck, now, work }
    }
}

pub fn quantile(sorted: &[i64], q: f64) -> Option<i64> {
    if sorted.is_empty() {
        return None;
    }
    let k = ((sorted.len() - 1) as f64 * q).round() as usize;
    Some(sorted[k]).filter(|v| *v != BEYOND && *v != i64::MIN)
}

fn opt(v: i64) -> Value {
    if v == BEYOND || v == i64::MIN {
        Value::Null
    } else {
        json!(v)
    }
}

/// Days histogram of finish samples (for the little chart).
fn histogram(sorted: &[i64]) -> Value {
    let vals: Vec<i64> = sorted.iter().copied().filter(|v| *v != BEYOND && *v != i64::MIN).collect();
    let (Some(&lo), Some(&hi)) = (vals.first(), vals.last()) else { return json!(null) };
    let bins = 16usize;
    let w = ((hi - lo) / bins as i64).max(1);
    let mut h = vec![0usize; bins];
    for v in &vals {
        h[(((v - lo) / w) as usize).min(bins - 1)] += 1;
    }
    json!({ "from": lo, "width": w, "counts": h })
}

fn project_summary(sim: &Sim, pid: &str, name: &str, due: Option<i64>) -> Value {
    let (f, ok) = sim.proj.get(pid).cloned().unwrap_or_default();
    let has_due = sim.nodes.iter().any(|n| n.leaf && n.project == pid && n.due.is_some());
    let span = sim.idx.get(pid).map(|&i| sim.span[i]).unwrap_or_else(|| {
        let mut s = (BEYOND, i64::MIN);
        for (i, n) in sim.nodes.iter().enumerate() {
            if n.leaf && n.project == pid {
                s = (s.0.min(sim.span[i].0), s.1.max(sim.span[i].1));
            }
        }
        s
    });
    let work: i64 = sim.nodes.iter().filter(|n| n.leaf && n.project == pid).map(|n| n.likely).sum();
    let no_est = sim.nodes.iter().filter(|n| n.leaf && n.project == pid && !n.has_est).count();
    json!({
        "id": pid, "name": name, "due": due, "start": opt(span.0), "finish": opt(span.1),
        "p50": quantile(&f, 0.5), "p85": quantile(&f, 0.85), "p95": quantile(&f, 0.95),
        "onTime": if has_due && !f.is_empty() { json!(ok as f64 / f.len() as f64) } else { Value::Null },
        "work": work, "noEstimate": no_est, "hist": histogram(&f),
    })
}

fn meta(sim: &Sim) -> Value {
    json!({
        "now": sim.now, "samples": sim.samples, "factor": sim.factor, "timed": sim.timed, "actions": sim.leaves,
        "workStart": sim.work.0, "workEnd": sim.work.1, "workDays": sim.work.2,
        "allDone": { "p50": quantile(&sim.all_done, 0.5), "p85": quantile(&sim.all_done, 0.85), "p95": quantile(&sim.all_done, 0.95) },
        "stuck": sim.stuck.len(),
    })
}

/// `timeline {}` → every project with remaining work, by likely finish.
pub fn overview(sim: &Sim) -> Value {
    let mut ps: Vec<Value> = Vec::new();
    for (pid, _) in &sim.proj {
        let (name, due) = match sim.idx.get(pid) {
            Some(&i) => (sim.nodes[i].name.clone(), sim.nodes[i].due),
            None => ("Inbox".to_string(), None),
        };
        ps.push(project_summary(sim, pid, &name, due));
    }
    ps.sort_by_key(|p| (p["finish"].as_i64().unwrap_or(BEYOND), p["name"].as_str().unwrap_or("").to_string()));
    json!({ "meta": meta(sim), "projects": ps })
}

/// `timeline {project}` → the project's outline with bars, links and its forecast.
pub fn project(sim: &Sim, pid: &str) -> R<Value> {
    let mut rows = Vec::new();
    let mut edges = Vec::new();
    let root = sim.idx.get(pid).copied();
    let name = root.map(|i| sim.nodes[i].name.clone()).unwrap_or_else(|| "Inbox".into());
    let due = root.and_then(|i| sim.nodes[i].due);
    fn walk(sim: &Sim, i: usize, depth: usize, rows: &mut Vec<Value>, edges: &mut Vec<Value>) {
        let n = &sim.nodes[i];
        let (s, f) = sim.span[i];
        let external: Vec<Value> = n
            .after
            .iter()
            .filter_map(|t| sim.idx.get(t).map(|&j| (t, j)))
            .filter(|(_, j)| sim.nodes[*j].project != n.project)
            .map(|(t, j)| json!({ "id": t, "name": sim.nodes[j].name, "finish": opt(sim.span[j].1) }))
            .collect();
        rows.push(json!({
            "id": n.id, "name": n.name, "depth": depth, "group": !n.leaf, "seq": n.seq,
            "start": opt(s), "finish": opt(f), "due": n.due, "flagged": n.flagged,
            "late": n.due.is_some_and(|d| f != BEYOND && f > d),
            "est": if n.leaf { json!(n.likely) } else { Value::Null }, "hasEst": n.has_est, "lo": n.lo, "hi": n.hi,
            "planned": n.planned, "sens": if n.leaf { json!((sim.sens[i] * 100.0).round() / 100.0) } else { Value::Null },
            "waitsOn": external,
        }));
        for t in &n.after {
            if let Some(&j) = sim.idx.get(t) {
                if sim.nodes[j].project == n.project {
                    edges.push(json!({ "from": t, "to": n.id, "kind": "link" }));
                }
            }
        }
        if n.seq {
            for w in n.children.windows(2) {
                edges.push(json!({ "from": sim.nodes[w[0]].id, "to": sim.nodes[w[1]].id, "kind": "seq" }));
            }
        }
        for &c in &n.children {
            walk(sim, c, depth + 1, rows, edges);
        }
    }
    match root {
        Some(r) => {
            if sim.nodes[r].seq {
                for w in sim.nodes[r].children.windows(2) {
                    edges.push(json!({ "from": sim.nodes[w[0]].id, "to": sim.nodes[w[1]].id, "kind": "seq" }));
                }
            }
            for &c in &sim.nodes[r].children {
                walk(sim, c, 0, &mut rows, &mut edges);
            }
        }
        None if pid == INBOX => {
            for i in 0..sim.nodes.len() {
                if sim.nodes[i].project == INBOX && sim.nodes[i].parent.is_none() {
                    walk(sim, i, 0, &mut rows, &mut edges);
                }
            }
        }
        None => return Err("That project has no remaining work, or it's on hold".into()),
    }
    let mut drivers: Vec<(f64, &Node)> = sim
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| n.leaf && n.project == pid)
        .map(|(i, n)| (sim.sens[i], n))
        .filter(|(s, _)| *s >= 0.15)
        .collect();
    drivers.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
    let drivers: Vec<Value> = drivers.iter().take(3).map(|(s, n)| json!({ "id": n.id, "name": n.name, "sens": (s * 100.0).round() / 100.0 })).collect();
    Ok(json!({
        "meta": meta(sim), "project": project_summary(sim, pid, &name, due), "rows": rows, "edges": edges, "drivers": drivers,
    }))
}

/// `timeline.odds` → {project id: {onTime, p50, p85}} for badges in lists.
pub fn odds(sim: &Sim) -> Value {
    let mut m = serde_json::Map::new();
    for (pid, (f, ok)) in &sim.proj {
        let has_due = sim.nodes.iter().any(|n| n.leaf && &n.project == pid && n.due.is_some());
        m.insert(
            pid.clone(),
            json!({ "onTime": if has_due && !f.is_empty() { json!(*ok as f64 / f.len() as f64) } else { Value::Null },
                    "p50": quantile(f, 0.5), "p85": quantile(f, 0.85) }),
        );
    }
    Value::Object(m)
}
