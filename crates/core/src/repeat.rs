//! Repeat rules. OmniFocus stores an iCalendar RRULE plus a method:
//!   fixed                    — next dates computed from the previous dates
//!   start-after-completion   — "defer another": next defer computed from completion
//!   due-after-completion     — "due again": next due computed from completion
//! All other dates move by the same delta, preserving their offsets.

use chrono::{Datelike, Duration, Local, NaiveDate, NaiveDateTime, TimeZone, Weekday};

#[derive(Debug, Clone, PartialEq)]
pub enum Freq {
    Minutely,
    Hourly,
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rule {
    pub freq: Freq,
    pub interval: i64,
    /// (ordinal, weekday); ordinal 0 = every.
    pub by_day: Vec<(i32, Weekday)>,
    pub by_month_day: Vec<i32>,
    pub by_month: Vec<u32>,
    pub until: Option<i64>,
    pub count: Option<i64>,
    pub by_set_pos: Vec<i32>,
}

fn wd(s: &str) -> Option<Weekday> {
    Some(match s {
        "MO" => Weekday::Mon,
        "TU" => Weekday::Tue,
        "WE" => Weekday::Wed,
        "TH" => Weekday::Thu,
        "FR" => Weekday::Fri,
        "SA" => Weekday::Sat,
        "SU" => Weekday::Sun,
        _ => return None,
    })
}

pub fn parse(s: &str) -> Option<Rule> {
    let mut r = Rule {
        freq: Freq::Daily,
        interval: 1,
        by_day: vec![],
        by_month_day: vec![],
        by_month: vec![],
        until: None,
        count: None,
        by_set_pos: vec![],
    };
    let mut have_freq = false;
    for part in s.trim().trim_start_matches("RRULE:").split(';') {
        let (k, v) = part.split_once('=')?;
        match k.trim().to_ascii_uppercase().as_str() {
            "FREQ" => {
                have_freq = true;
                r.freq = match v.to_ascii_uppercase().as_str() {
                    "MINUTELY" => Freq::Minutely,
                    "HOURLY" => Freq::Hourly,
                    "DAILY" => Freq::Daily,
                    "WEEKLY" => Freq::Weekly,
                    "MONTHLY" => Freq::Monthly,
                    "YEARLY" => Freq::Yearly,
                    _ => return None,
                }
            }
            "INTERVAL" => r.interval = v.parse().ok().filter(|n: &i64| *n > 0)?,
            "BYDAY" => {
                for d in v.split(',') {
                    let d = d.trim().to_ascii_uppercase();
                    let (num, name) = d.split_at(d.len().saturating_sub(2));
                    let n = if num.is_empty() { 0 } else { num.parse().ok()? };
                    r.by_day.push((n, wd(name)?));
                }
            }
            "BYMONTHDAY" => {
                r.by_month_day = v.split(',').filter_map(|x| x.trim().parse().ok()).collect()
            }
            "BYMONTH" => r.by_month = v.split(',').filter_map(|x| x.trim().parse().ok()).collect(),
            "UNTIL" => {
                let v = v.trim();
                r.until = NaiveDateTime::parse_from_str(v, "%Y%m%dT%H%M%SZ")
                    .map(|n| n.and_utc().timestamp_millis())
                    .ok()
                    .or_else(|| NaiveDateTime::parse_from_str(v, "%Y%m%dT%H%M%S").ok().map(to_ms))
                    .or_else(|| {
                        NaiveDate::parse_from_str(v, "%Y%m%d").ok().map(|d| {
                            d.and_hms_opt(23, 59, 59).unwrap().and_utc().timestamp_millis()
                        })
                    })
            }
            "COUNT" => r.count = v.parse().ok(),
            "BYSETPOS" => r.by_set_pos = v.split(',').filter_map(|x| x.trim().parse().ok()).filter(|n| *n != 0).collect(),
            _ => {} // WKST etc: tolerated, ignored
        }
    }
    have_freq.then_some(r)
}

pub(crate) fn local(ms: i64) -> NaiveDateTime {
    Local.timestamp_millis_opt(ms).single().map(|d| d.naive_local()).unwrap_or_default()
}

pub(crate) fn to_ms(n: NaiveDateTime) -> i64 {
    Local
        .from_local_datetime(&n)
        .earliest()
        .or_else(|| Local.from_local_datetime(&(n + Duration::hours(1))).earliest())
        .map(|d| d.timestamp_millis())
        .unwrap_or(0)
}

fn days_in_month(y: i32, m: u32) -> u32 {
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    (NaiveDate::from_ymd_opt(ny, nm, 1).unwrap() - NaiveDate::from_ymd_opt(y, m, 1).unwrap()).num_days() as u32
}

fn nth_weekday(y: i32, m: u32, n: i32, w: Weekday) -> Option<NaiveDate> {
    if n > 0 {
        NaiveDate::from_weekday_of_month_opt(y, m, w, n as u8)
    } else {
        let last = NaiveDate::from_ymd_opt(y, m, days_in_month(y, m))?;
        let back = (last.weekday().num_days_from_monday() + 7 - w.num_days_from_monday()) % 7;
        let d = last - Duration::days(back as i64 + 7 * ((-n) as i64 - 1));
        (d.month() == m).then_some(d)
    }
}

fn add_months(d: NaiveDate, n: i64) -> NaiveDate {
    let total = d.year() as i64 * 12 + d.month0() as i64 + n;
    let (y, m) = ((total.div_euclid(12)) as i32, (total.rem_euclid(12)) as u32 + 1);
    NaiveDate::from_ymd_opt(y, m, d.day().min(days_in_month(y, m))).unwrap()
}

/// Candidate dates in the period containing `p` (a period start) for monthly/yearly rules.
fn month_candidates(r: &Rule, y: i32, m: u32, anchor_day: u32) -> Vec<NaiveDate> {
    let mut v = Vec::new();
    for &md in &r.by_month_day {
        let dim = days_in_month(y, m) as i32;
        let d = if md < 0 { dim + 1 + md } else { md };
        if d >= 1 && d <= dim {
            v.push(NaiveDate::from_ymd_opt(y, m, d as u32).unwrap());
        }
    }
    for &(n, w) in &r.by_day {
        if n == 0 {
            let mut d = NaiveDate::from_ymd_opt(y, m, 1).unwrap();
            while d.month() == m {
                if d.weekday() == w {
                    v.push(d);
                }
                d += Duration::days(1);
            }
        } else if let Some(d) = nth_weekday(y, m, n, w) {
            v.push(d);
        }
    }
    if r.by_month_day.is_empty() && r.by_day.is_empty() {
        v.push(NaiveDate::from_ymd_opt(y, m, anchor_day.min(days_in_month(y, m))).unwrap());
    }
    v.sort();
    v
}

/// Next occurrence strictly after `after_ms`, using `anchor_ms` for the time of day
/// and as the phase reference for intervals (device-local wall time).
pub fn next_after(r: &Rule, anchor_ms: i64, after_ms: i64) -> Option<i64> {
    let res = match r.freq {
        // Sub-daily rules step in absolute time.
        Freq::Minutely | Freq::Hourly => {
            let step = if r.freq == Freq::Hourly { 3600_000 } else { 60_000 } * r.interval;
            let k = ((after_ms - anchor_ms).div_euclid(step)) + 1;
            Some(anchor_ms + k.max(1) * step)
        }
        _ => next_after_naive(r, local(anchor_ms), local(after_ms)).map(to_ms),
    };
    res.filter(|ms| r.until.is_none_or(|u| *ms <= u))
}

/// Timezone-free core of [`next_after`]: works on wall-clock times in any zone.
/// Ignores UNTIL/COUNT (callers apply them in their own time base).
pub fn next_after_naive(r: &Rule, anchor: NaiveDateTime, after: NaiveDateTime) -> Option<NaiveDateTime> {
    let tod = anchor.time();
    match r.freq {
        Freq::Minutely | Freq::Hourly => {
            let step = if r.freq == Freq::Hourly { Duration::hours(r.interval) } else { Duration::minutes(r.interval) };
            let k = (after - anchor).num_seconds().div_euclid(step.num_seconds()) + 1;
            Some(anchor + step * k.max(1) as i32)
        }
        Freq::Daily => {
            let ad = anchor.date();
            let mut d = after.date();
            let diff = (d - ad).num_days().max(0);
            d = ad + Duration::days(diff - diff % r.interval);
            for _ in 0..800 {
                let c = d.and_time(tod);
                if c > after && (r.by_month.is_empty() || r.by_month.contains(&c.month())) {
                    return Some(c);
                }
                d += Duration::days(r.interval);
            }
            None
        }
        Freq::Weekly => {
            let days: Vec<Weekday> = if r.by_day.is_empty() {
                vec![anchor.weekday()]
            } else {
                r.by_day.iter().map(|x| x.1).collect()
            };
            let week0 = anchor.date() - Duration::days(anchor.weekday().num_days_from_monday() as i64);
            let aw = after.date() - Duration::days(after.weekday().num_days_from_monday() as i64);
            let wk_diff = ((aw - week0).num_days() / 7).max(0);
            let mut wk = week0 + Duration::weeks(wk_diff - wk_diff % r.interval);
            for _ in 0..600 {
                let mut cands: Vec<NaiveDateTime> = days
                    .iter()
                    .map(|w| (wk + Duration::days(w.num_days_from_monday() as i64)).and_time(tod))
                    .collect();
                cands.sort();
                if let Some(c) = cands.into_iter().find(|c| *c > after) {
                    return Some(c);
                }
                wk += Duration::weeks(r.interval);
            }
            None
        }
        Freq::Monthly | Freq::Yearly => {
            let months_step = if r.freq == Freq::Monthly { r.interval } else { 12 * r.interval };
            let am = NaiveDate::from_ymd_opt(anchor.year(), anchor.month(), 1).unwrap();
            let fm = NaiveDate::from_ymd_opt(after.year(), after.month(), 1).unwrap();
            let mdiff = ((fm.year() - am.year()) as i64 * 12 + fm.month() as i64 - am.month() as i64).max(0);
            let mut m = add_months(am, mdiff - mdiff % months_step);
            for _ in 0..1200 {
                let months: Vec<u32> = if r.freq == Freq::Yearly && !r.by_month.is_empty() {
                    r.by_month.clone()
                } else {
                    vec![m.month()]
                };
                let mut cands = Vec::new();
                for mo in months {
                    if let Some(first) = NaiveDate::from_ymd_opt(m.year(), mo, 1) {
                        cands.extend(month_candidates(r, first.year(), first.month(), anchor.day()));
                    }
                }
                cands.sort();
                if !r.by_set_pos.is_empty() {
                    let n = cands.len() as i32;
                    let picked: Vec<NaiveDate> = r
                        .by_set_pos
                        .iter()
                        .filter_map(|&p| {
                            let i = if p > 0 { p - 1 } else { n + p };
                            (0..n).contains(&i).then(|| cands[i as usize])
                        })
                        .collect();
                    cands = picked;
                    cands.sort();
                }
                if let Some(c) = cands.into_iter().map(|c| c.and_time(tod)).find(|c| *c > after) {
                    return Some(c);
                }
                m = add_months(m, months_step);
            }
            None
        }
    }
}

pub struct Dates {
    pub defer: Option<i64>,
    pub due: Option<i64>,
    pub planned: Option<i64>,
}

/// Compute the next occurrence's dates. Returns None when the rule is exhausted.
pub fn advance(rule: &Rule, method: &str, d: &Dates, completed_at: i64) -> Option<Dates> {
    let (anchor, after) = match method {
        "start-after-completion" => {
            let a = d.defer.or(d.due).or(d.planned)?;
            (a, completed_at)
        }
        "due-after-completion" => {
            let a = d.due.or(d.defer).or(d.planned)?;
            (a, completed_at)
        }
        _ => {
            let a = d.due.or(d.defer).or(d.planned)?;
            (a, a)
        }
    };
    let next = if method == "fixed" || method.is_empty() {
        next_after(rule, anchor, after)?
    } else {
        // Re-anchor at completion day while keeping the original time of day.
        let tod = local(anchor).time();
        let base = to_ms(local(completed_at).date().and_time(tod));
        let base = if base > completed_at { base } else { base };
        // First occurrence of the pattern at or after completion, counting the interval from it.
        let first = match rule.freq {
            Freq::Daily | Freq::Hourly | Freq::Minutely => base,
            _ => next_after(&Rule { interval: 1, ..rule.clone() }, base, base - 1)?,
        };
        next_after(rule, first, first)?
    };
    let delta = next - anchor;
    Some(Dates {
        defer: d.defer.map(|x| x + delta),
        due: d.due.map(|x| x + delta),
        planned: d.planned.map(|x| x + delta),
    })
}

/// Human-readable summary for the UI.
pub fn describe(s: &str, method: &str) -> String {
    let Some(r) = parse(s) else { return s.to_string() };
    let unit = match r.freq {
        Freq::Minutely => "minute",
        Freq::Hourly => "hour",
        Freq::Daily => "day",
        Freq::Weekly => "week",
        Freq::Monthly => "month",
        Freq::Yearly => "year",
    };
    let mut out = if r.interval == 1 { format!("Every {unit}") } else { format!("Every {} {unit}s", r.interval) };
    if !r.by_day.is_empty() {
        let names: Vec<String> = r
            .by_day
            .iter()
            .map(|(n, w)| {
                let w = format!("{w:?}");
                match n {
                    0 => w,
                    -1 => format!("last {w}"),
                    n => format!("#{n} {w}"),
                }
            })
            .collect();
        out.push_str(&format!(" on {}", names.join(", ")));
    }
    if !r.by_month_day.is_empty() {
        let v: Vec<String> = r.by_month_day.iter().map(|d| if *d == -1 { "last day".into() } else { d.to_string() }).collect();
        out.push_str(&format!(" on day {}", v.join(", ")));
    }
    out.push_str(match method {
        "start-after-completion" => " · defer after completion",
        "due-after-completion" => " · due after completion",
        _ => "",
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ms(y: i32, m: u32, d: u32, h: u32) -> i64 {
        to_ms(NaiveDate::from_ymd_opt(y, m, d).unwrap().and_hms_opt(h, 0, 0).unwrap())
    }
    #[test]
    fn weekly_byday() {
        let r = parse("FREQ=WEEKLY;BYDAY=MO,WE,FR").unwrap();
        // 2026-12-02 is a Wednesday
        let a = ms(2026, 12, 2, 17);
        assert_eq!(next_after(&r, a, a), Some(ms(2026, 12, 4, 17)));
        assert_eq!(next_after(&r, a, ms(2026, 12, 4, 17)), Some(ms(2026, 12, 7, 17)));
    }
    #[test]
    fn monthly_last_friday_and_clamp() {
        let r = parse("FREQ=MONTHLY;BYDAY=-1FR").unwrap();
        let a = ms(2026, 12, 25, 9);
        assert_eq!(next_after(&r, a, a), Some(ms(2027, 1, 29, 9)));
        let r = parse("FREQ=MONTHLY").unwrap();
        let a = ms(2027, 1, 31, 9);
        assert_eq!(next_after(&r, a, a), Some(ms(2027, 2, 28, 9)));
    }
    #[test]
    fn fixed_and_after_completion() {
        let r = parse("FREQ=DAILY;INTERVAL=2").unwrap();
        let d = Dates { defer: Some(ms(2026, 12, 1, 8)), due: Some(ms(2026, 12, 1, 17)), planned: None };
        let n = advance(&r, "fixed", &d, ms(2026, 12, 9, 10)).unwrap();
        assert_eq!(n.due, Some(ms(2026, 12, 3, 17)));
        assert_eq!(n.defer, Some(ms(2026, 12, 3, 8)));
        let n = advance(&r, "due-after-completion", &d, ms(2026, 12, 9, 10)).unwrap();
        assert_eq!(n.due, Some(ms(2026, 12, 11, 17)));
    }
}
