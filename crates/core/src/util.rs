use std::cell::Cell;

thread_local! {
    static RNG: Cell<u64> = const { Cell::new(0x9E37_79B9_7F4A_7C15) };
}

/// Seed the id generator (call once with entropy from `crypto.getRandomValues`).
pub fn seed(s: u64) {
    RNG.with(|r| r.set(s ^ (now_ms() as u64).rotate_left(17) ^ 0x2545_F491_4F6C_DD1D));
}

fn next_u64() -> u64 {
    // wyrand: tiny, fast, good statistical quality. Ids need uniqueness, not secrecy.
    RNG.with(|r| {
        let s = r.get().wrapping_add(0xA076_1D64_78BD_642F);
        r.set(s);
        let t = (s as u128).wrapping_mul((s ^ 0xE703_7ED1_A0B4_28DB) as u128);
        ((t >> 64) as u64) ^ (t as u64)
    })
}

const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

/// OmniFocus-style 11 character identifier.
pub fn new_id() -> String {
    let mut out = String::with_capacity(11);
    let mut x = next_u64();
    let mut y = next_u64();
    for i in 0..11 {
        let src = if i < 6 { &mut x } else { &mut y };
        out.push(ALPHABET[(*src % 62) as usize] as char);
        *src /= 62;
    }
    out
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn ms_to_iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

pub fn iso_to_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(d.timestamp_millis());
    }
    // OmniFocus sometimes writes floating (zone-less) dates for "floating" times.
    for f in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(n) = chrono::NaiveDateTime::parse_from_str(s, f) {
            use chrono::TimeZone;
            return chrono::Local.from_local_datetime(&n).earliest().map(|d| d.timestamp_millis());
        }
    }
    None
}

/// Rank used for "append at end" — spaced so manual reordering rarely renumbers.
pub const RANK_STEP: i64 = 1 << 16;

/// "Dec 11" in local time (labels in search chips).
pub fn fmt_day_short(ms: i64) -> String {
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(ms).single().map(|d| d.format("%b %-d").to_string()).unwrap_or_default()
}

/// "45m", "2h", "1h30m".
pub fn fmt_minutes_short(m: i64) -> String {
    match (m / 60, m % 60) {
        (0, r) => format!("{r}m"),
        (h, 0) => format!("{h}h"),
        (h, r) => format!("{h}h{r}m"),
    }
}
