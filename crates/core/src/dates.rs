//! Natural-language date entry, in the spirit of OmniFocus's date fields:
//! "tom", "fri 2pm", "+3d", "2w", "next month", "dec 25", "12/25 9:30", "noon".

use chrono::{Datelike, Duration, Local, NaiveDate, NaiveTime, TimeZone, Weekday};

fn weekday(s: &str) -> Option<Weekday> {
    let s = s.trim_end_matches('.');
    if s.len() < 2 {
        return None;
    }
    for (full, w) in [
        ("monday", Weekday::Mon),
        ("tuesday", Weekday::Tue),
        ("wednesday", Weekday::Wed),
        ("thursday", Weekday::Thu),
        ("friday", Weekday::Fri),
        ("saturday", Weekday::Sat),
        ("sunday", Weekday::Sun),
    ] {
        if full.starts_with(s) && (s.len() >= 3 || matches!(s, "mo" | "tu" | "we" | "th" | "fr" | "sa" | "su")) {
            return Some(w);
        }
    }
    None
}

fn month(s: &str) -> Option<u32> {
    let s = s.trim_end_matches('.');
    if s.len() < 3 {
        return None;
    }
    const M: [&str; 12] = [
        "january", "february", "march", "april", "may", "june", "july", "august", "september",
        "october", "november", "december",
    ];
    M.iter().position(|m| m.starts_with(s)).map(|i| i as u32 + 1)
}

fn parse_time(s: &str) -> Option<NaiveTime> {
    match s {
        "noon" => return NaiveTime::from_hms_opt(12, 0, 0),
        "midnight" => return NaiveTime::from_hms_opt(0, 0, 0),
        "morning" => return NaiveTime::from_hms_opt(9, 0, 0),
        "evening" | "tonight" => return NaiveTime::from_hms_opt(19, 0, 0),
        "afternoon" => return NaiveTime::from_hms_opt(14, 0, 0),
        _ => {}
    }
    let (body, pm, am) = if let Some(b) = s.strip_suffix("pm").or_else(|| s.strip_suffix('p')) {
        (b, true, false)
    } else if let Some(b) = s.strip_suffix("am").or_else(|| s.strip_suffix('a')) {
        (b, false, true)
    } else {
        (s, false, false)
    };
    if body.is_empty() || !body.chars().all(|c| c.is_ascii_digit() || c == ':') {
        return None;
    }
    let (h, m) = match body.split_once(':') {
        Some((h, m)) => (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?),
        None if body.len() >= 3 && !(pm || am) => return None,
        None if body.len() >= 3 => {
            let n: u32 = body.parse().ok()?;
            (n / 100, n % 100)
        }
        None => (body.parse().ok()?, 0),
    };
    // A bare number without colon/am/pm is ambiguous with a day; caller decides.
    if !(pm || am) && !body.contains(':') {
        return None;
    }
    let h = match (h, pm, am) {
        (12, false, true) => 0,
        (h, true, _) if h < 12 => h + 12,
        (h, _, _) => h,
    };
    NaiveTime::from_hms_opt(h, m, 0)
}

/// Parse `input` relative to `now_ms`. `default_time` = (hour, minute) used when no
/// time is given. Returns UTC milliseconds.
/// "9:00 am" / "9 p.m." → "9:00am" / "9pm" (the app itself displays times as "9:00 AM").
fn join_meridiem(s: &str) -> String {
    let s = s.replace("a.m.", "am").replace("p.m.", "pm");
    let toks: Vec<&str> = s.split_whitespace().collect();
    let mut out: Vec<String> = Vec::with_capacity(toks.len());
    for t in toks {
        let prev_is_time = out.last().is_some_and(|p| p.ends_with(|c: char| c.is_ascii_digit()));
        if (t == "am" || t == "pm") && prev_is_time {
            out.last_mut().unwrap().push_str(t);
        } else {
            out.push(t.to_string());
        }
    }
    out.join(" ")
}

pub fn parse(input: &str, now_ms: i64, default_time: (u32, u32)) -> Option<i64> {
    let now = Local.timestamp_millis_opt(now_ms).single()?.naive_local();
    let today = now.date();
    let s = join_meridiem(&input.trim().to_lowercase().replace(',', " "));
    if s.is_empty() {
        return None;
    }
    let toks: Vec<&str> = s.split_whitespace().collect();
    let mut date: Option<NaiveDate> = None;
    let mut time: Option<NaiveTime> = None;
    let mut rel: Option<Duration> = None;
    let mut i = 0;
    let mut used = vec![false; toks.len()];
    while i < toks.len() {
        let t = toks[i];
        let next = toks.get(i + 1).copied();
        let mut consumed = 1;
        let ok = (|| -> Option<()> {
            match t {
                "now" => {
                    date = Some(today);
                    time = Some(now.time());
                }
                "today" | "tod" | "tdy" => date = Some(today),
                "tomorrow" | "tom" | "tmr" | "tmrw" => date = Some(today + Duration::days(1)),
                "yesterday" | "yest" => date = Some(today - Duration::days(1)),
                "tonight" => {
                    date = Some(today);
                    time = parse_time("tonight");
                }
                "this" => {
                    // "this fri", "this evening"
                    let n = next?;
                    if let Some(w) = weekday(n) {
                        let off = (w.num_days_from_monday() as i64 - today.weekday().num_days_from_monday() as i64).rem_euclid(7);
                        date = Some(today + Duration::days(off));
                    } else {
                        time = Some(parse_time(n)?);
                        date.get_or_insert(today);
                    }
                    consumed = 2;
                }
                "next" => {
                    let n = next?;
                    consumed = 2;
                    if let Some(w) = weekday(n) {
                        let mut off = (w.num_days_from_monday() as i64 - today.weekday().num_days_from_monday() as i64).rem_euclid(7);
                        if off == 0 {
                            off = 7;
                        }
                        date = Some(today + Duration::days(off));
                    } else {
                        match n.trim_end_matches('s') {
                            "week" | "wk" => {
                                let off = 7 - today.weekday().num_days_from_monday() as i64;
                                date = Some(today + Duration::days(off));
                            }
                            "month" | "mo" => {
                                let (y, m) = if today.month() == 12 { (today.year() + 1, 1) } else { (today.year(), today.month() + 1) };
                                date = NaiveDate::from_ymd_opt(y, m, 1);
                            }
                            "year" | "yr" => date = NaiveDate::from_ymd_opt(today.year() + 1, 1, 1),
                            _ => return None,
                        }
                    }
                }
                "in" => {
                    let n = next?;
                    let amount: i64 = n.parse().ok().or_else(|| match n {
                        "a" | "an" | "one" => Some(1),
                        "two" => Some(2),
                        "three" => Some(3),
                        _ => None,
                    })?;
                    let unit = toks.get(i + 2)?;
                    rel = Some(unit_dur(unit, amount, today)?);
                    consumed = 3;
                }
                "at" | "@" | "on" | "by" => {}
                _ => {
                    // +3d / 3d / -1w / 2h
                    let (sign, body) = match t.as_bytes()[0] {
                        b'+' => (1, &t[1..]),
                        b'-' => (-1, &t[1..]),
                        _ => (1, t),
                    };
                    let split = body.find(|c: char| !c.is_ascii_digit()).unwrap_or(body.len());
                    if split > 0 && split < body.len() && !body.contains(':') {
                        if let (Ok(n), unit) = (body[..split].parse::<i64>(), &body[split..]) {
                            if let Some(d) = unit_dur(unit, sign * n, today) {
                                rel = Some(rel.unwrap_or_default() + d);
                                return Some(());
                            }
                        }
                    }
                    if let Some(tm) = parse_time(t) {
                        time = Some(tm);
                        return Some(());
                    }
                    if let Some(w) = weekday(t) {
                        let mut off = (w.num_days_from_monday() as i64 - today.weekday().num_days_from_monday() as i64).rem_euclid(7);
                        if off == 0 {
                            off = 7;
                        }
                        date = Some(today + Duration::days(off));
                        return Some(());
                    }
                    if let Some(m) = month(t) {
                        // "dec 25 [2027]"
                        let d: u32 = next.and_then(|n| n.trim_end_matches(|c: char| c.is_alphabetic()).parse().ok()).unwrap_or(1);
                        if next.is_some_and(|n| n.trim_end_matches(|c: char| c.is_alphabetic()).parse::<u32>().is_ok()) {
                            consumed = 2;
                        }
                        let mut y = today.year();
                        if let Some(yy) = toks.get(i + consumed).and_then(|n| n.parse::<i32>().ok()).filter(|y| *y > 1900) {
                            y = yy;
                            consumed += 1;
                        } else if NaiveDate::from_ymd_opt(y, m, d)? < today {
                            y += 1;
                        }
                        date = NaiveDate::from_ymd_opt(y, m, d);
                        return date.map(|_| ());
                    }
                    // "25 dec"
                    if let (Ok(d), Some(m)) = (t.trim_end_matches(|c: char| c.is_alphabetic()).parse::<u32>(), next.and_then(month)) {
                        consumed = 2;
                        let mut y = today.year();
                        if NaiveDate::from_ymd_opt(y, m, d)? < today {
                            y += 1;
                        }
                        date = NaiveDate::from_ymd_opt(y, m, d);
                        return date.map(|_| ());
                    }
                    // ISO 2026-12-25 or 12/25[/2027] or 12-25
                    if let Ok(d) = NaiveDate::parse_from_str(t, "%Y-%m-%d") {
                        date = Some(d);
                        return Some(());
                    }
                    let parts: Vec<&str> = t.split(['/', '-', '.']).collect();
                    if parts.len() >= 2 && parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())) {
                        let m: u32 = parts[0].parse().ok()?;
                        let d: u32 = parts[1].parse().ok()?;
                        let y = match parts.get(2) {
                            Some(y) => {
                                let y: i32 = y.parse().ok()?;
                                if y < 100 { 2000 + y } else { y }
                            }
                            None => {
                                let y = today.year();
                                if NaiveDate::from_ymd_opt(y, m, d)? < today { y + 1 } else { y }
                            }
                        };
                        date = NaiveDate::from_ymd_opt(y, m, d);
                        return date.map(|_| ());
                    }
                    // Bare hour like "5" after a date → treat as time 5pm-ish? Keep strict.
                    return None;
                }
            }
            Some(())
        })();
        if ok.is_none() {
            return None;
        }
        for u in used.iter_mut().skip(i).take(consumed) {
            *u = true;
        }
        i += consumed;
    }
    let base_date = date.unwrap_or(today);
    let tm = time.unwrap_or_else(|| NaiveTime::from_hms_opt(default_time.0, default_time.1, 0).unwrap());
    let mut dt = base_date.and_time(tm);
    if let Some(r) = rel {
        // Hour/minute offsets are relative to now, day offsets keep the default time.
        if r.num_seconds() % 86400 != 0 && date.is_none() && time.is_none() {
            dt = now + r;
        } else {
            dt += r;
        }
    }
    Local.from_local_datetime(&dt).earliest().map(|d| d.timestamp_millis())
}

fn unit_dur(unit: &str, n: i64, today: NaiveDate) -> Option<Duration> {
    Some(match unit.trim_end_matches('s') {
        "d" | "day" => Duration::days(n),
        "w" | "wk" | "week" => Duration::weeks(n),
        "h" | "hr" | "hour" => Duration::hours(n),
        "min" | "minute" => Duration::minutes(n),
        "m" | "mo" | "month" => {
            let total = today.year() as i64 * 12 + today.month0() as i64 + n;
            let (y, m) = (total.div_euclid(12) as i32, total.rem_euclid(12) as u32 + 1);
            let mut d = today.day();
            while NaiveDate::from_ymd_opt(y, m, d).is_none() {
                d -= 1;
            }
            NaiveDate::from_ymd_opt(y, m, d)? - today
        }
        "y" | "yr" | "year" => {
            let y = today.year() + n as i32;
            let d = NaiveDate::from_ymd_opt(y, today.month(), today.day())
                .or_else(|| NaiveDate::from_ymd_opt(y, today.month(), 28))?;
            d - today
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn at(y: i32, m: u32, d: u32, h: u32, mi: u32) -> i64 {
        Local.with_ymd_and_hms(y, m, d, h, mi, 0).unwrap().timestamp_millis()
    }
    #[test]
    fn basics() {
        let now = at(2026, 12, 5, 10, 0); // Saturday
        let dt = (17, 0);
        assert_eq!(parse("tom", now, dt), Some(at(2026, 12, 6, 17, 0)));
        assert_eq!(parse("today 9am", now, dt), Some(at(2026, 12, 5, 9, 0)));
        assert_eq!(parse("fri", now, dt), Some(at(2026, 12, 11, 17, 0)));
        assert_eq!(parse("mon 2:30pm", now, dt), Some(at(2026, 12, 7, 14, 30)));
        assert_eq!(parse("+3d", now, dt), Some(at(2026, 12, 8, 17, 0)));
        assert_eq!(parse("2w", now, dt), Some(at(2026, 12, 19, 17, 0)));
        assert_eq!(parse("1m", now, dt), Some(at(2027, 1, 5, 17, 0)));
        assert_eq!(parse("dec 25", now, dt), Some(at(2026, 12, 25, 17, 0)));
        assert_eq!(parse("jan 3", now, dt), Some(at(2027, 1, 3, 17, 0)));
        assert_eq!(parse("12/31 noon", now, dt), Some(at(2026, 12, 31, 12, 0)));
        assert_eq!(parse("2027-02-01", now, dt), Some(at(2027, 2, 1, 17, 0)));
        assert_eq!(parse("next week", now, dt), Some(at(2026, 12, 7, 17, 0)));
        assert_eq!(parse("in 2 days", now, dt), Some(at(2026, 12, 7, 17, 0)));
        assert_eq!(parse("17:45", now, dt), Some(at(2026, 12, 5, 17, 45)));
        assert_eq!(parse("2h", now, dt), Some(at(2026, 12, 5, 12, 0)));
        assert_eq!(parse("garbage", now, dt), None);
    }
}
