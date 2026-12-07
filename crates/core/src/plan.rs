//! Day planner: lay out a day's actions around its calendar events.
//!
//! Candidates are the Forecast's items for that day (past due, due, the forecast tag,
//! planned, becoming available) plus flagged available actions on today's plan. Items
//! planned at a specific time stay there; the rest fill the free time inside work hours in
//! priority order (past due, due soonest, flagged, forecast tag, planned, becoming available),
//! never before now (today) or before the item becomes available. Each takes its estimate,
//! or 30 minutes. What doesn't fit is listed as unscheduled.
//!
//! Nothing is written: the plan is recomputed from the data each time. Dragging a block in
//! the app sets the item's planned date, which pins it here.

use crate::ops::R;
use chrono::{Duration, Local, TimeZone};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::HashSet;

const DEFAULT_EST: i64 = 30;
const MIN: i64 = 60_000;
const SNAP: i64 = 5 * MIN;

fn snap_up(t: i64) -> i64 {
    (t + SNAP - 1).div_euclid(SNAP) * SNAP
}

/// `plan.day {day?, start?, end?}` with work hours as minutes after midnight (9:00–18:00).
pub fn day(conn: &Connection, a: &Value, now: i64) -> R<Value> {
    let fc = crate::query::forecast(conn, a, now)?;
    let day = fc["day"].as_i64().ok_or("bad day")?;
    let date = Local.timestamp_millis_opt(day).single().ok_or("bad day")?.date_naive();
    let at = |mins: i64| {
        let d = date + Duration::days(mins.div_euclid(1440));
        let m = mins.rem_euclid(1440);
        Local
            .from_local_datetime(&d.and_hms_opt((m / 60) as u32, (m % 60) as u32, 0).unwrap())
            .earliest()
            .map(|x| x.timestamp_millis())
            .unwrap_or(day + m * MIN)
    };
    let ws = a.get("start").and_then(|v| v.as_i64()).unwrap_or(9 * 60).clamp(0, 1439);
    let we = a.get("end").and_then(|v| v.as_i64()).unwrap_or(18 * 60).clamp(ws + 15, 1440);
    let (wstart, wend) = (at(ws), at(we));
    let next_day = crate::query::local_midnight(date + Duration::days(1));
    let is_today = day == crate::query::day_start(now);

    // Busy time: timed events (all-day events are shown, but don't block).
    let events = fc["events"].as_array().cloned().unwrap_or_default();
    let mut busy: Vec<(i64, i64)> = events
        .iter()
        .filter(|e| !e["ad"].as_bool().unwrap_or(false))
        .filter_map(|e| Some((e["s"].as_i64()?, e["e"].as_i64()?)))
        .filter(|(s, e)| e > s)
        .collect();

    // Candidates, by priority.
    let mut seen = HashSet::new();
    let mut cands: Vec<(i64, Value)> = Vec::new();
    for g in fc["groups"].as_array().into_iter().flatten() {
        let rank = match g["key"].as_str() {
            Some("overdue") => 0,
            Some("due") => 1,
            Some("tagged") => 3,
            Some("planned") => 4,
            _ => 5,
        };
        for r in g["rows"].as_array().into_iter().flatten() {
            if r["s"] == "b" || !seen.insert(r["id"].as_str().unwrap_or("").to_string()) {
                continue;
            }
            let rank = if rank > 2 && r["f"] == 1 { 2 } else { rank };
            cands.push((rank, r.clone()));
        }
    }
    if is_today {
        let flagged = crate::query::list(conn, &json!({ "view": "flagged" }), now)?;
        for g in flagged["groups"].as_array().into_iter().flatten() {
            for r in g["rows"].as_array().into_iter().flatten() {
                if r["s"] == "a" && r.get("ip").is_none() && seen.insert(r["id"].as_str().unwrap_or("").to_string()) {
                    cands.push((2, r.clone()));
                }
            }
        }
    }
    cands.sort_by_key(|(rank, r)| (*rank, r["du"].as_i64().unwrap_or(i64::MAX)));

    let dur = |r: &Value| r["es"].as_i64().filter(|m| *m > 0).unwrap_or(DEFAULT_EST) * MIN;
    let mut blocks: Vec<Value> = Vec::new();
    let mut later = Vec::new();
    // First the items planned at a time of day: they're fixed.
    for (_, r) in &cands {
        match r["pl"].as_i64() {
            Some(p) if p >= day && p < next_day && p != day => {
                let e = p + dur(r);
                busy.push((p, e));
                blocks.push(json!({ "item": r, "s": p, "e": e, "fixed": true }));
            }
            _ => later.push(r.clone()),
        }
    }
    busy.sort();
    let mut unscheduled = Vec::new();
    let floor = if is_today { snap_up(now.max(wstart)) } else { wstart };
    for r in later {
        let d = dur(&r);
        let earliest = r["df"].as_i64().map_or(floor, |df| floor.max(snap_up(df)));
        let mut t = earliest;
        let mut placed = None;
        while t + d <= wend {
            match busy.iter().find(|(s, e)| *s < t + d && *e > t) {
                Some((_, e)) => t = snap_up(*e),
                None => {
                    placed = Some(t);
                    break;
                }
            }
        }
        match placed {
            Some(s) => {
                busy.push((s, s + d));
                busy.sort();
                let late = r["du"].as_i64().is_some_and(|du| s + d > du);
                blocks.push(json!({ "item": r, "s": s, "e": s + d, "fixed": false, "late": late }));
            }
            None => unscheduled.push(r),
        }
    }
    blocks.sort_by_key(|b| b["s"].as_i64());

    // Totals inside work hours (from now, for today).
    let from = if is_today { now.clamp(wstart, wend) } else { wstart };
    let overlap = |s: i64, e: i64| (e.min(wend) - s.max(from)).max(0);
    let mut ev: Vec<(i64, i64)> = events
        .iter()
        .filter(|e| !e["ad"].as_bool().unwrap_or(false))
        .filter_map(|e| Some((e["s"].as_i64()?, e["e"].as_i64()?)))
        .collect();
    ev.sort();
    let mut meetings = 0;
    let mut cur = from;
    for (s, e) in ev {
        let s = s.max(cur);
        if e > s {
            meetings += overlap(s, e);
            cur = e;
        }
    }
    let available = (wend - from).max(0) - meetings;
    let work: i64 = blocks.iter().filter(|b| !b["fixed"].as_bool().unwrap_or(false) || b["s"].as_i64() >= Some(from)).map(|b| overlap(b["s"].as_i64().unwrap_or(0), b["e"].as_i64().unwrap_or(0))).sum::<i64>()
        + unscheduled.iter().map(dur).sum::<i64>();
    Ok(json!({
        "title": fc["title"], "day": day, "start": wstart, "end": wend, "now": now, "today": is_today,
        "events": events, "blocks": blocks, "unscheduled": unscheduled,
        "totals": { "work": work / MIN, "meetings": meetings / MIN, "free": available / MIN, "over": work > available }
    }))
}
