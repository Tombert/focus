//! iCalendar (RFC 5545) import: parsing, time zones and recurrence expansion.
//!
//! Events are expanded into concrete occurrences (UTC ms) for a window, so the
//! Forecast reads them with an indexed range query. Handles RRULE/RDATE/EXDATE,
//! moved or cancelled instances (RECURRENCE-ID), all-day and multi-day events,
//! VTIMEZONE definitions, and IANA zone names via a host-provided resolver.

use crate::ops::R;
use crate::repeat::{self, Rule};
use chrono::{Duration, NaiveDate, NaiveDateTime};
use std::cell::RefCell;
use std::collections::HashSet;

// ------------------------------------------------------------------ content lines

#[derive(Debug, Clone)]
pub struct Prop {
    pub name: String,
    pub params: Vec<(String, String)>,
    pub value: String,
}

impl Prop {
    pub fn param(&self, k: &str) -> Option<&str> {
        self.params.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, Clone, Default)]
pub struct Comp {
    pub name: String,
    pub props: Vec<Prop>,
    pub subs: Vec<Comp>,
}

impl Comp {
    pub fn get(&self, n: &str) -> Option<&Prop> {
        self.props.iter().find(|p| p.name == n)
    }
    pub fn all<'a>(&'a self, n: &'a str) -> impl Iterator<Item = &'a Prop> + 'a {
        self.props.iter().filter(move |p| p.name == n)
    }
    pub fn text(&self, n: &str) -> String {
        self.get(n).map(|p| unescape(&p.value)).unwrap_or_default()
    }
}

fn unescape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut it = v.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('n' | 'N') => out.push('\n'),
                Some(o) => out.push(o),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn parse_line(line: &str) -> Option<Prop> {
    // NAME *(;PARAM=VALUE[,VALUE]) : VALUE — ':' and ';' inside quotes don't count.
    let mut in_q = false;
    let mut split = None;
    for (i, c) in line.char_indices() {
        match c {
            '"' => in_q = !in_q,
            ':' if !in_q => {
                split = Some(i);
                break;
            }
            _ => {}
        }
    }
    let i = split?;
    let (head, value) = (&line[..i], &line[i + 1..]);
    let mut parts = Vec::new();
    let (mut start, mut in_q) = (0, false);
    for (j, c) in head.char_indices() {
        match c {
            '"' => in_q = !in_q,
            ';' if !in_q => {
                parts.push(&head[start..j]);
                start = j + 1;
            }
            _ => {}
        }
    }
    parts.push(&head[start..]);
    let name = parts[0].trim().to_ascii_uppercase();
    // Apple/Google group prefixes ("item1.X-FOO") are irrelevant here.
    let params = parts[1..]
        .iter()
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| (k.trim().to_ascii_uppercase(), v.trim().trim_matches('"').to_string()))
        .collect();
    Some(Prop { name, params, value: value.to_string() })
}

/// Parse into top-level components (normally one VCALENDAR).
pub fn parse(src: &str) -> Vec<Comp> {
    let src = src.trim_start_matches('\u{feff}');
    // Unfold: a line starting with space/tab continues the previous one.
    let mut lines: Vec<String> = Vec::new();
    for raw in src.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        if (raw.starts_with(' ') || raw.starts_with('\t')) && !lines.is_empty() {
            lines.last_mut().unwrap().push_str(&raw[1..]);
        } else if !raw.is_empty() {
            lines.push(raw.to_string());
        }
    }
    let mut stack: Vec<Comp> = Vec::new();
    let mut top = Vec::new();
    for l in &lines {
        let Some(p) = parse_line(l) else { continue };
        match p.name.as_str() {
            "BEGIN" => stack.push(Comp { name: p.value.trim().to_ascii_uppercase(), ..Default::default() }),
            "END" => {
                if let Some(c) = stack.pop() {
                    match stack.last_mut() {
                        Some(parent) => parent.subs.push(c),
                        None => top.push(c),
                    }
                }
            }
            _ => {
                if let Some(c) = stack.last_mut() {
                    c.props.push(p);
                }
            }
        }
    }
    top
}

// ------------------------------------------------------------------ date-times

#[derive(Debug, Clone, PartialEq)]
pub enum Dt {
    Date(NaiveDate),
    Float(NaiveDateTime),
    Utc(NaiveDateTime),
    Tz(NaiveDateTime, String),
}

impl Dt {
    fn wall(&self) -> NaiveDateTime {
        match self {
            Dt::Date(d) => d.and_hms_opt(0, 0, 0).unwrap(),
            Dt::Float(n) | Dt::Utc(n) | Dt::Tz(n, _) => *n,
        }
    }
}

fn parse_dt_str(v: &str, tzid: Option<&str>, date_only: bool) -> Option<Dt> {
    let v = v.trim();
    if date_only || (v.len() == 8 && !v.contains('T')) {
        return NaiveDate::parse_from_str(&v[..8.min(v.len())], "%Y%m%d").ok().map(Dt::Date);
    }
    if let Some(u) = v.strip_suffix('Z').or_else(|| v.strip_suffix('z')) {
        return NaiveDateTime::parse_from_str(u, "%Y%m%dT%H%M%S").ok().map(Dt::Utc);
    }
    let n = NaiveDateTime::parse_from_str(v, "%Y%m%dT%H%M%S").ok()?;
    Some(match tzid {
        Some(t) if !t.is_empty() => Dt::Tz(n, t.to_string()),
        _ => Dt::Float(n),
    })
}

fn dt_values(p: &Prop) -> Vec<Dt> {
    let date_only = p.param("VALUE").is_some_and(|v| v.eq_ignore_ascii_case("DATE"));
    if p.param("VALUE").is_some_and(|v| v.eq_ignore_ascii_case("PERIOD")) {
        // RDATE periods: use the start of each period.
        return p.value.split(',').filter_map(|x| parse_dt_str(x.split('/').next()?, p.param("TZID"), false)).collect();
    }
    p.value.split(',').filter_map(|x| parse_dt_str(x, p.param("TZID"), date_only)).collect()
}

fn dt(p: Option<&Prop>) -> Option<Dt> {
    dt_values(p?).into_iter().next()
}

/// ISO 8601 duration as used by iCalendar: [+-]P[nW] or [+-]P[nD][T[nH][nM][nS]].
fn parse_duration(v: &str) -> Option<Duration> {
    let v = v.trim();
    let (neg, v) = match v.as_bytes().first()? {
        b'-' => (true, &v[1..]),
        b'+' => (false, &v[1..]),
        _ => (false, v),
    };
    let v = v.strip_prefix('P').or_else(|| v.strip_prefix('p'))?;
    let (mut total, mut num, mut in_time) = (Duration::zero(), 0i64, false);
    for c in v.chars() {
        match c.to_ascii_uppercase() {
            '0'..='9' => num = num * 10 + c.to_digit(10)? as i64,
            'T' => in_time = true,
            'W' => (total, num) = (total + Duration::weeks(num), 0),
            'D' => (total, num) = (total + Duration::days(num), 0),
            'H' if in_time => (total, num) = (total + Duration::hours(num), 0),
            'M' if in_time => (total, num) = (total + Duration::minutes(num), 0),
            'S' if in_time => (total, num) = (total + Duration::seconds(num), 0),
            _ => return None,
        }
    }
    Some(if neg { -total } else { total })
}

// ------------------------------------------------------------------ time zones

thread_local! {
    static TZ_HOOK: RefCell<Option<Box<dyn Fn(&str, i64) -> Option<i32>>>> = const { RefCell::new(None) };
}

/// Install a resolver for named zones without a VTIMEZONE in the file: returns the
/// UTC offset in seconds of zone `name` at `utc_ms`, or None if the zone is unknown.
/// The worker provides one backed by `Intl.DateTimeFormat`.
pub fn set_tz_resolver(f: impl Fn(&str, i64) -> Option<i32> + 'static) {
    TZ_HOOK.with(|h| *h.borrow_mut() = Some(Box::new(f)));
}

/// UTC offset (seconds) of a named zone at `utc_ms`, if the host resolver knows it.
pub fn named_offset(name: &str, utc: i64) -> Option<i32> {
    hook(name, utc)
}

/// Is `name` a zone the host knows? None when no resolver is installed (native builds).
pub fn zone_known(name: &str) -> Option<bool> {
    TZ_HOOK.with(|h| h.borrow().as_ref().map(|f| f(name, 0).is_some()))
}

/// Wall-clock time in a named zone → UTC ms.
pub fn wall_to_utc(name: &str, wall: NaiveDateTime) -> Option<i64> {
    let guess = wall.and_utc().timestamp_millis();
    let o1 = hook(name, guess)? as i64 * 1000;
    let o2 = hook(name, guess - o1)? as i64 * 1000;
    Some(guess - o2)
}

fn hook(name: &str, utc: i64) -> Option<i32> {
    TZ_HOOK.with(|h| h.borrow().as_ref().and_then(|f| f(name, utc)))
}

#[derive(Debug, Clone)]
struct Obs {
    start: NaiveDateTime,
    from: i32,
    to: i32,
    rule: Option<Rule>,
    rdates: Vec<NaiveDateTime>,
}

fn parse_offset(v: &str) -> Option<i32> {
    let v = v.trim();
    let (sign, d) = match v.as_bytes().first()? {
        b'-' => (-1, &v[1..]),
        b'+' => (1, &v[1..]),
        _ => (1, v),
    };
    if d.len() < 4 {
        return None;
    }
    let h: i32 = d[0..2].parse().ok()?;
    let m: i32 = d[2..4].parse().ok()?;
    let s: i32 = d.get(4..6).and_then(|x| x.parse().ok()).unwrap_or(0);
    Some(sign * (h * 3600 + m * 60 + s))
}

impl Obs {
    fn utc(&self, n: NaiveDateTime) -> i64 {
        n.and_utc().timestamp_millis() - self.from as i64 * 1000
    }

    /// The latest onset of this observance at or before `utc`.
    fn latest_onset(&self, utc: i64) -> Option<i64> {
        if self.utc(self.start) > utc {
            return None;
        }
        let mut best = self.utc(self.start);
        for &rd in &self.rdates {
            let u = self.utc(rd);
            if u <= utc && u > best {
                best = u;
            }
        }
        if let Some(r) = &self.rule {
            let wall = chrono::DateTime::from_timestamp_millis(utc + self.from as i64 * 1000)?.naive_utc();
            let mut cur = repeat::next_after_naive(r, self.start, (wall - Duration::days(400)).max(self.start))?;
            for _ in 0..100 {
                let u = self.utc(cur);
                if u > utc || r.until.is_some_and(|x| u > x) {
                    break;
                }
                best = best.max(u);
                cur = repeat::next_after_naive(r, self.start, cur)?;
            }
        }
        Some(best)
    }
}

#[derive(Debug, Clone)]
struct VTz {
    id: String,
    obs: Vec<Obs>,
}

impl VTz {
    fn from_comp(c: &Comp) -> Option<Self> {
        let id = c.get("TZID")?.value.trim().to_string();
        let obs = c
            .subs
            .iter()
            .filter(|s| s.name == "STANDARD" || s.name == "DAYLIGHT")
            .filter_map(|s| {
                Some(Obs {
                    start: dt(s.get("DTSTART"))?.wall(),
                    from: parse_offset(&s.get("TZOFFSETFROM")?.value)?,
                    to: parse_offset(&s.get("TZOFFSETTO")?.value)?,
                    rule: s.get("RRULE").and_then(|p| repeat::parse(&p.value)),
                    rdates: s.all("RDATE").flat_map(dt_values).map(|d| d.wall()).collect(),
                })
            })
            .collect::<Vec<_>>();
        (!obs.is_empty()).then_some(VTz { id, obs })
    }

    fn offset_at(&self, utc: i64) -> i32 {
        let mut best: Option<(i64, i32)> = None;
        for o in &self.obs {
            if let Some(on) = o.latest_onset(utc) {
                if best.is_none_or(|b| on > b.0) {
                    best = Some((on, o.to));
                }
            }
        }
        best.map(|b| b.1).unwrap_or_else(|| self.obs.iter().min_by_key(|o| o.start).map(|o| o.from).unwrap_or(0))
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Zone {
    Utc,
    Local,
    V(usize),
    Named(String),
}

struct Zones {
    vtz: Vec<VTz>,
}

impl Zones {
    fn resolve(&self, tzid: &str) -> Zone {
        if let Some(i) = self.vtz.iter().position(|z| z.id == tzid) {
            return Zone::V(i);
        }
        if tzid.eq_ignore_ascii_case("UTC") || tzid.eq_ignore_ascii_case("GMT") || tzid == "Etc/UTC" {
            return Zone::Utc;
        }
        // Plain IANA names, or ones wrapped in a vendor prefix ("/mozilla.org/…/Europe/Paris").
        let segs: Vec<&str> = tzid.split('/').filter(|s| !s.is_empty()).collect();
        let mut cands = vec![tzid.to_string()];
        for k in [3, 2] {
            if segs.len() > k {
                cands.push(segs[segs.len() - k..].join("/"));
            }
        }
        for c in cands {
            if hook(&c, 0).is_some() {
                return Zone::Named(c);
            }
        }
        Zone::Local // unknown zone: treat as floating
    }

    fn zone_of(&self, d: &Dt, fallback: &Zone) -> Zone {
        match d {
            Dt::Date(_) => Zone::Local,
            Dt::Utc(_) => Zone::Utc,
            Dt::Tz(_, t) => self.resolve(t),
            Dt::Float(_) => fallback.clone(),
        }
    }

    fn offset(&self, z: &Zone, utc: i64) -> i32 {
        match z {
            Zone::Utc | Zone::Local => 0,
            Zone::V(i) => self.vtz[*i].offset_at(utc),
            Zone::Named(n) => hook(n, utc).unwrap_or(0),
        }
    }

    fn to_utc(&self, z: &Zone, n: NaiveDateTime) -> i64 {
        match z {
            Zone::Utc => n.and_utc().timestamp_millis(),
            Zone::Local => repeat::to_ms(n),
            _ => {
                let guess = n.and_utc().timestamp_millis();
                let o1 = self.offset(z, guess) as i64 * 1000;
                let o2 = self.offset(z, guess - o1) as i64 * 1000;
                guess - o2
            }
        }
    }

    fn utc_of(&self, d: &Dt, fallback: &Zone) -> i64 {
        self.to_utc(&self.zone_of(d, fallback), d.wall())
    }
}

// ------------------------------------------------------------------ expansion

#[derive(Debug, Clone, PartialEq)]
pub struct Occ {
    pub uid: String,
    pub start: i64,
    pub end: i64,
    pub all_day: bool,
    pub title: String,
    pub location: String,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Todo {
    pub uid: String,
    pub title: String,
    pub note: String,
    pub due: Option<i64>,
    pub defer: Option<i64>,
    pub flagged: bool,
    pub done: bool,
    pub rrule: Option<String>,
    pub tags: Vec<String>,
}

#[derive(Debug, Default)]
pub struct Calendar {
    pub name: Option<String>,
    pub occs: Vec<Occ>,
    pub masters: usize,
    pub todos: Vec<Todo>,
}

enum Len {
    Wall(Duration),
    Exact(i64),
}

const MAX_OCCS_PER_EVENT: usize = 5000;

/// Expand a calendar file: occurrences overlapping [win_from, win_to), plus its to-dos.
/// Date-only to-do dates get `due_hour` / `defer_hour` local time.
pub fn expand(src: &str, win_from: i64, win_to: i64, due_hour: u32, defer_hour: u32) -> R<Calendar> {
    let tops = parse(src);
    let cals: Vec<&Comp> = tops.iter().filter(|c| c.name == "VCALENDAR").collect();
    if cals.is_empty() {
        return Err("Not an iCalendar (.ics) file.".into());
    }
    let mut out = Calendar::default();
    for cal in cals {
        if out.name.is_none() {
            out.name = Some(cal.text("X-WR-CALNAME")).filter(|s| !s.trim().is_empty());
        }
        let zones = Zones { vtz: cal.subs.iter().filter(|c| c.name == "VTIMEZONE").filter_map(VTz::from_comp).collect() };
        // Calendar-wide default zone for floating times, if declared.
        let float_zone = cal.get("X-WR-TIMEZONE").map(|p| zones.resolve(p.value.trim())).unwrap_or(Zone::Local);
        let events: Vec<&Comp> = cal.subs.iter().filter(|c| c.name == "VEVENT").collect();
        // Moved/cancelled instances replace the master's occurrence at RECURRENCE-ID.
        let mut overridden: HashSet<(String, i64)> = HashSet::new();
        for ev in &events {
            if let Some(rid) = dt(ev.get("RECURRENCE-ID")) {
                overridden.insert((ev.text("UID"), zones.utc_of(&rid, &float_zone)));
            }
        }
        for (i, ev) in events.iter().enumerate() {
            let is_override = ev.get("RECURRENCE-ID").is_some();
            if !is_override {
                out.masters += 1;
            }
            if ev.text("STATUS").eq_ignore_ascii_case("CANCELLED") {
                continue;
            }
            let Some(start) = dt(ev.get("DTSTART")) else { continue };
            let uid = Some(ev.text("UID")).filter(|u| !u.is_empty()).unwrap_or_else(|| format!("#{i}"));
            let all_day = matches!(start, Dt::Date(_));
            let zone = zones.zone_of(&start, &float_zone);
            let wall0 = start.wall();
            let len = if let Some(end) = dt(ev.get("DTEND")) {
                if zones.zone_of(&end, &float_zone) == zone {
                    Len::Wall(end.wall() - wall0)
                } else {
                    Len::Exact(zones.utc_of(&end, &float_zone) - zones.to_utc(&zone, wall0))
                }
            } else if let Some(d) = ev.get("DURATION").and_then(|p| parse_duration(&p.value)) {
                Len::Wall(d)
            } else {
                Len::Wall(if all_day { Duration::days(1) } else { Duration::zero() })
            };
            let occ = |wall: NaiveDateTime| -> (i64, i64) {
                let s = zones.to_utc(&zone, wall);
                let e = match &len {
                    Len::Wall(d) => zones.to_utc(&zone, wall + *d),
                    Len::Exact(ms) => s + ms,
                };
                (s, e.max(s))
            };
            let base = Occ {
                uid: uid.clone(),
                start: 0,
                end: 0,
                all_day,
                title: Some(ev.text("SUMMARY")).filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "(No title)".into()),
                location: ev.text("LOCATION"),
                note: ev.text("DESCRIPTION"),
            };
            let push = |s: i64, e: i64, out: &mut Vec<Occ>| {
                if s < win_to && (e > win_from || s >= win_from) {
                    out.push(Occ { start: s, end: e, ..base.clone() });
                }
            };
            let rule = if is_override { None } else { ev.get("RRULE").and_then(|p| repeat::parse(&p.value)) };
            let Some(rule) = rule else {
                let (s, e) = occ(wall0);
                push(s, e, &mut out.occs);
                continue;
            };
            let exdates: HashSet<i64> = ev.all("EXDATE").flat_map(dt_values).map(|d| zones.utc_of(&d, &zone)).collect();
            let skip = |s: i64| exdates.contains(&s) || overridden.contains(&(uid.clone(), s));
            let (s0, e0) = occ(wall0);
            let span = (e0 - s0).max(0);
            let mut wall = wall0;
            if rule.count.is_none() && s0 + span < win_from - 3 * 86_400_000 {
                // Jump close to the window instead of walking years of history.
                let target = chrono::DateTime::from_timestamp_millis(win_from - span - 3 * 86_400_000).unwrap().naive_utc();
                match repeat::next_after_naive(&rule, wall0, target) {
                    Some(w) => wall = w,
                    None => continue,
                }
            }
            let mut n = 0usize;
            let mut emitted = 0usize;
            for _ in 0..100_000 {
                let (s, e) = occ(wall);
                if rule.until.is_some_and(|u| s > u) || rule.count.is_some_and(|c| n as i64 >= c) || s >= win_to {
                    break;
                }
                n += 1;
                if !skip(s) {
                    let before = out.occs.len();
                    push(s, e, &mut out.occs);
                    emitted += out.occs.len() - before;
                    if emitted >= MAX_OCCS_PER_EVENT {
                        break;
                    }
                }
                match repeat::next_after_naive(&rule, wall0, wall) {
                    Some(nx) if nx > wall => wall = nx,
                    _ => break,
                }
            }
            for rd in ev.all("RDATE").flat_map(dt_values) {
                let (s, e) = occ(rd.wall());
                if !skip(s) && s != s0 {
                    push(s, e, &mut out.occs);
                }
            }
        }
        for td in cal.subs.iter().filter(|c| c.name == "VTODO") {
            let status = td.text("STATUS").to_ascii_uppercase();
            let when = |p: &str, hour: u32| {
                dt(td.get(p)).map(|d| match d {
                    Dt::Date(day) => repeat::to_ms(day.and_hms_opt(hour, 0, 0).unwrap()),
                    other => zones.utc_of(&other, &float_zone),
                })
            };
            let prio: i64 = td.text("PRIORITY").trim().parse().unwrap_or(0);
            out.todos.push(Todo {
                uid: td.text("UID"),
                title: Some(td.text("SUMMARY")).filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "(No title)".into()),
                note: td.text("DESCRIPTION"),
                due: when("DUE", due_hour),
                defer: when("DTSTART", defer_hour),
                flagged: (1..=4).contains(&prio),
                done: status == "COMPLETED" || status == "CANCELLED" || td.get("COMPLETED").is_some(),
                rrule: td.get("RRULE").map(|p| p.value.trim().to_string()),
                tags: td
                    .all("CATEGORIES")
                    .flat_map(|p| {
                        // Split on unescaped commas.
                        let mut v = Vec::new();
                        let mut cur = String::new();
                        let mut esc = false;
                        for c in p.value.chars() {
                            match (esc, c) {
                                (false, '\\') => esc = true,
                                (false, ',') => v.push(std::mem::take(&mut cur)),
                                (_, c) => {
                                    cur.push(c);
                                    esc = false;
                                }
                            }
                        }
                        v.push(cur);
                        v
                    })
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect(),
            });
        }
    }
    out.occs.sort_by_key(|o| (o.start, o.end));
    Ok(out)
}
