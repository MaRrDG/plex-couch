//! FileList hit & run deadline guard (pure logic).
//!
//! FileList wants every downloaded torrent seeded to ratio 1 **or** 48 h within 7 days (the
//! code asks 49 h for margin, like the seed keeper). The PC is only on a few hours a day, so a
//! torrent that finished on a weekday evening can miss the 48 h. For every completed FileList
//! torrent in the categories `radarr`, `sonarr` and the ratio boost's category:
//!
//! - `deadline` = qBittorrent `added_on` + 7 days (conservative: the window can only be
//!   shorter than the one FileList counts from the end of the download);
//! - `need` = max(0, 49 h − seeded) (the seed keeper's ledger seconds, else qBittorrent's
//!   `seeding_time`), 0 once ratio ≥ 1;
//! - `expected` = the seconds the PC will be on from now until the deadline according to a
//!   weekly schedule (`jobs.hr_guard.schedule`, local time);
//! - **at risk** = need > 0 and expected − need < margin (3 h): fewer than 3 spare hours, so
//!   skipping one usual evening would miss the deadline. A fresh torrent is not at risk: a
//!   week of the default schedule (55.5 h) covers 49 h with ~6.5 h to spare;
//! - **missed** = past the deadline with need > 0 (reported only).
//!
//! Everything here is O(torrents × days ≤ 8) and makes no call of its own. Local time comes
//! from [`LocalTz`] (Windows' own time zone rules in production, fixed or rule-based zones in
//! tests), so DST changes shift the windows the way the wall clock does.

use crate::app::AppState;
use crate::jobs::common::job_cfg;
use crate::logic::torrents::release_title;
use serde_json::{json, Map, Value};

/// FileList counts 7 days.
pub const WINDOW_SECONDS: i64 = 7 * 86_400;
/// 48 h plus an hour of margin (the seed keeper's figure).
pub const NEED_SECONDS: f64 = crate::jobs::seed_keeper::HR_SECONDS;
pub const HR_RATIO: f64 = 1.0;
/// Spare hours below which a torrent is at risk (about half a weekday evening).
pub const DEFAULT_MARGIN_HOURS: f64 = 3.0;
/// The default hard stop of "Oprește după seed".
pub const DEFAULT_STOP: &str = "06:00";
/// The absolute cap of "Oprește după seed"; the config may only lower it.
pub const MAX_CAP_HOURS: f64 = 12.0;
/// Never walk more days than this (a broken `added_on` cannot make the loop long).
const MAX_DAYS: i64 = 31;
const NBSP: char = '\u{a0}';

// -- local time ------------------------------------------------------------------------------

/// The local zone: seconds to add to a unix time to get the local wall clock.
pub trait LocalTz: Send + Sync {
    fn offset(&self, unix: i64) -> i64;
}

/// The Windows time zone of the PC (its DST rules for the year of the date asked).
pub struct SystemTz;

impl LocalTz for SystemTz {
    #[cfg(windows)]
    fn offset(&self, unix: i64) -> i64 {
        use windows_sys::Win32::Foundation::SYSTEMTIME;
        use windows_sys::Win32::System::Time::SystemTimeToTzSpecificLocalTime;
        let (y, mo, d, h, mi, s) = civil(unix);
        if !(1601..=30827).contains(&y) {
            return 0;
        }
        let utc = SYSTEMTIME {
            wYear: y as u16,
            wMonth: mo as u16,
            wDayOfWeek: 0,
            wDay: d as u16,
            wHour: h as u16,
            wMinute: mi as u16,
            wSecond: s as u16,
            wMilliseconds: 0,
        };
        // SAFETY: two SYSTEMTIME structs we own; null means the active time zone.
        let mut local: SYSTEMTIME = unsafe { std::mem::zeroed() };
        let ok = unsafe { SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) };
        if ok == 0 {
            return 0;
        }
        let l = days_from_civil(local.wYear as i64, local.wMonth as u32, local.wDay as u32) * 86_400
            + local.wHour as i64 * 3600
            + local.wMinute as i64 * 60
            + local.wSecond as i64;
        l - unix
    }

    #[cfg(not(windows))]
    fn offset(&self, _unix: i64) -> i64 {
        0 // UTC fallback, like the log (the app only runs on Windows)
    }
}

/// A fixed offset (tests).
pub struct FixedTz(pub i64);

impl LocalTz for FixedTz {
    fn offset(&self, _unix: i64) -> i64 {
        self.0
    }
}

pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    crate::logic::movies::days_from_civil(y, m, d)
}

/// `(year, month, day)` of a day number since 1970-01-01 (Howard Hinnant's algorithm).
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `(y, m, d, h, min, s)` of a unix time read as UTC.
fn civil(t: i64) -> (i64, u32, u32, i64, i64, i64) {
    let (y, m, d) = civil_from_days(t.div_euclid(86_400));
    let r = t.rem_euclid(86_400);
    (y, m, d, r / 3600, r % 3600 / 60, r % 60)
}

/// The local wall clock of `unix`, as seconds since 1970-01-01 00:00 local.
pub fn local_secs(tz: &dyn LocalTz, unix: i64) -> i64 {
    unix + tz.offset(unix)
}

/// The unix time of a local wall clock time. Twice through the offset, so it is right on
/// both sides of a DST change; a time inside the spring-forward gap lands within the hour.
pub fn local_to_unix(tz: &dyn LocalTz, local: i64) -> i64 {
    let guess = local - tz.offset(local);
    local - tz.offset(guess)
}

/// The local day number (days since 1970-01-01) of `unix`.
pub fn local_day(tz: &dyn LocalTz, unix: i64) -> i64 {
    local_secs(tz, unix).div_euclid(86_400)
}

/// 0 = Monday ... 6 = Sunday (1970-01-01 was a Thursday).
pub fn weekday(day: i64) -> i64 {
    (day + 3).rem_euclid(7)
}

/// `YYYY-MM-DD` of the local day of `unix`.
pub fn local_date(tz: &dyn LocalTz, unix: i64) -> String {
    let (y, m, d) = civil_from_days(local_day(tz, unix));
    format!("{y:04}-{m:02}-{d:02}")
}

/// `HH:MM` local.
pub fn local_hm(tz: &dyn LocalTz, unix: i64) -> String {
    let r = local_secs(tz, unix).rem_euclid(86_400);
    format!("{:02}:{:02}", r / 3600, r % 3600 / 60)
}

const DAYS_RO: [&str; 7] = ["luni", "marți", "miercuri", "joi", "vineri", "sâmbătă", "duminică"];

/// "azi 22:00", "mâine 22:00", "duminică 22:00" (relative to `now`).
pub fn when_text(tz: &dyn LocalTz, at: i64, now: i64) -> String {
    let (d, today) = (local_day(tz, at), local_day(tz, now));
    let day = match d - today {
        0 => "azi",
        1 => "mâine",
        _ => DAYS_RO[weekday(d) as usize],
    };
    format!("{day} {}", local_hm(tz, at))
}

/// The first unix time after `now` whose local clock reads `minutes` past midnight.
pub fn next_local_time(tz: &dyn LocalTz, now: i64, minutes: i64) -> i64 {
    let day = local_day(tz, now);
    for d in day..day + 3 {
        let t = local_to_unix(tz, d * 86_400 + minutes * 60);
        if t > now {
            return t;
        }
    }
    now + 86_400 // unreachable with a sane zone; still bounded
}

// -- the weekly schedule ------------------------------------------------------------------------

/// One day's on-window, minutes after local midnight (`end` up to 1440 = 24:00).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub start: i64,
    pub end: i64,
}

/// When the PC is usually on: Monday-Friday and Saturday-Sunday. `None`: off all day.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Schedule {
    pub weekday: Option<Window>,
    pub weekend: Option<Window>,
}

impl Default for Schedule {
    fn default() -> Schedule {
        Schedule {
            weekday: Some(Window { start: 18 * 60, end: 23 * 60 + 30 }),
            weekend: Some(Window { start: 10 * 60, end: 24 * 60 }),
        }
    }
}

impl Schedule {
    pub fn window(&self, day: i64) -> Option<Window> {
        if weekday(day) >= 5 {
            self.weekend
        } else {
            self.weekday
        }
    }
}

/// `"HH:MM"`, 00:00 to 24:00, as minutes.
pub fn parse_hm(s: &str) -> Option<i64> {
    let (h, m) = s.trim().split_once(':')?;
    if h.is_empty() || h.len() > 2 || m.len() != 2 {
        return None;
    }
    let (h, m) = (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?);
    if !(0..=59).contains(&m) || !(0..=24).contains(&h) || (h == 24 && m != 0) {
        return None;
    }
    Some(h * 60 + m)
}

/// `["18:00", "23:30"]`: Some(window); start >= end (e.g. `["00:00", "00:00"]`): Some(None),
/// off that day; anything else: None (the caller keeps the default).
fn parse_window(v: &Value) -> Option<Option<Window>> {
    let a = v.as_array().filter(|a| a.len() == 2)?;
    let start = parse_hm(a[0].as_str()?)?;
    let end = parse_hm(a[1].as_str()?)?;
    Some(if start < end { Some(Window { start, end }) } else { None })
}

/// Seconds of scheduled on-time inside `[from, to)`. With `skip_current`, a window that has
/// already started at `from` counts for nothing (after-seed: tonight is over as soon as the
/// PC shuts down, so only windows still to come count).
pub fn expected_secs(sched: &Schedule, tz: &dyn LocalTz, from: i64, to: i64, skip_current: bool) -> f64 {
    if to <= from {
        return 0.0;
    }
    let first = local_day(tz, from);
    let last = local_day(tz, to).min(first + MAX_DAYS);
    let mut total = 0i64;
    for day in first..=last {
        let Some(w) = sched.window(day) else { continue };
        let start = local_to_unix(tz, day * 86_400 + w.start * 60);
        let end = local_to_unix(tz, day * 86_400 + w.end * 60);
        if skip_current && start <= from {
            continue;
        }
        let (a, b) = (start.max(from), end.min(to));
        if b > a {
            total += b - a;
        }
    }
    total as f64
}

// -- settings -------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    pub schedule: Schedule,
    /// At risk when the scheduled hours left exceed the need by less than this (seconds).
    pub margin_secs: f64,
    /// The default hard stop of "Oprește după seed", minutes after midnight.
    pub stop: i64,
    /// The after-seed cap in seconds (at most 12 h).
    pub cap_secs: f64,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings { enabled: true, schedule: Schedule::default(), margin_secs: DEFAULT_MARGIN_HOURS * 3600.0, stop: 6 * 60, cap_secs: MAX_CAP_HOURS * 3600.0 }
    }
}

/// `jobs.hr_guard` from the config; a bad value keeps its default.
pub fn settings(app: &AppState) -> Settings {
    let cfg = |k: &str| job_cfg(app, "hr_guard", k);
    settings_from(&|k| cfg(k))
}

pub fn settings_from(get: &dyn Fn(&str) -> Option<Value>) -> Settings {
    let d = Settings::default();
    let mut schedule = d.schedule;
    if let Some(Value::Object(s)) = get("schedule") {
        if let Some(w) = s.get("weekday").and_then(parse_window) {
            schedule.weekday = w;
        }
        if let Some(w) = s.get("weekend").and_then(parse_window) {
            schedule.weekend = w;
        }
    }
    let num = |k: &str| get(k).and_then(|v| v.as_f64()).filter(|x| x.is_finite());
    Settings {
        enabled: get("enabled").and_then(|v| v.as_bool()).unwrap_or(d.enabled),
        schedule,
        // 0 flags only what the schedule cannot cover at all; a day of margin is plenty.
        margin_secs: num("margin_hours").map_or(d.margin_secs, |h| h.clamp(0.0, 24.0) * 3600.0),
        stop: get("stop").and_then(|v| v.as_str().and_then(parse_hm)).filter(|m| *m < 24 * 60).unwrap_or(d.stop),
        cap_secs: num("cap_hours").map_or(d.cap_secs, |h| h.clamp(1.0, MAX_CAP_HOURS) * 3600.0),
    }
}

// -- the rule ---------------------------------------------------------------------------------------

/// One completed FileList torrent the guard looks at.
#[derive(Clone, Debug, PartialEq)]
pub struct HrInput {
    /// Lower case.
    pub hash: String,
    /// The short title ("Lupin S01", "The Godfather (1972)").
    pub title: String,
    pub added_on: i64,
    /// Seconds seeded (the ledger, else qBittorrent).
    pub seeded: f64,
    pub ratio: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HrEval {
    pub hash: String,
    pub title: String,
    pub deadline: i64,
    pub seeded: f64,
    /// Seconds still to seed (0 once done).
    pub need: f64,
    /// Seconds the PC is expected to be on until the deadline.
    pub expected: f64,
    pub at_risk: bool,
    pub missed: bool,
}

/// What the seed keeper saw on its last successful tick (unix `at`): the guard's inputs.
/// Memory only; the after-seed shutdown works from it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HrReport {
    pub at: f64,
    pub inputs: Vec<HrInput>,
}

pub fn need_secs(seeded: f64, ratio: f64) -> f64 {
    // Ratio 1 satisfies the rule; a non-finite figure is unknown and never flagged.
    if ratio >= HR_RATIO || !seeded.is_finite() {
        return 0.0;
    }
    (NEED_SECONDS - seeded.max(0.0)).max(0.0)
}

pub fn evaluate(i: &HrInput, now: i64, s: &Settings, tz: &dyn LocalTz, skip_current: bool) -> HrEval {
    let deadline = i.added_on + WINDOW_SECONDS;
    let need = need_secs(i.seeded, i.ratio);
    let missed = need > 0.0 && now > deadline;
    let expected = if missed { 0.0 } else { expected_secs(&s.schedule, tz, now, deadline, skip_current) };
    HrEval {
        hash: i.hash.clone(),
        title: i.title.clone(),
        deadline,
        seeded: i.seeded,
        need,
        expected,
        at_risk: !missed && need > 0.0 && expected - need < s.margin_secs,
        missed,
    }
}

/// A raw qBittorrent torrent as guard input: completed, in one of `categories` (lower case),
/// with an `added_on`. `seeded`: the ledger's seconds when it knows the torrent.
pub fn input_of(t: &Value, seeded: Option<f64>, categories: &[&str]) -> Option<HrInput> {
    let hash = t.get("hash").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
    let cat = t.get("category").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
    let progress = t.get("progress").and_then(Value::as_f64).unwrap_or(0.0);
    let added_on = t.get("added_on").and_then(Value::as_i64).filter(|a| *a > 0)?;
    if hash.is_empty() || progress < 1.0 || cat.is_empty() || !categories.contains(&cat.as_str()) {
        return None;
    }
    let qb = t.get("seeding_time").and_then(Value::as_f64).unwrap_or(0.0);
    Some(HrInput {
        hash,
        title: release_title(t.get("name").and_then(Value::as_str)),
        added_on,
        seeded: seeded.unwrap_or(qb),
        ratio: t.get("ratio").and_then(Value::as_f64).unwrap_or(0.0),
    })
}

/// Whole hours, rounded up, at least 1 while anything is left.
pub fn need_hours(need: f64) -> i64 {
    if need <= 0.0 {
        0
    } else {
        ((need / 3600.0).ceil() as i64).max(1)
    }
}

pub fn hours_text(h: i64) -> String {
    format!("{h}{NBSP}h")
}

/// "1 torent", "3 torente", "20 de torente".
pub fn torrents_text(n: usize) -> String {
    if n == 1 {
        "1 torent".into()
    } else if n % 100 >= 20 || (n > 0 && n.is_multiple_of(100)) {
        format!("{n} de torente")
    } else {
        format!("{n} torente")
    }
}

/// At-risk torrents first by deadline (then title), so lists stay stable.
pub fn by_deadline<'a>(evals: impl Iterator<Item = &'a HrEval>) -> Vec<&'a HrEval> {
    let mut v: Vec<&HrEval> = evals.collect();
    v.sort_by(|a, b| a.deadline.cmp(&b.deadline).then_with(|| a.title.cmp(&b.title)));
    v
}

/// How many torrents a message names before "și încă N".
pub const LIST_MAX: usize = 3;

/// The ntfy text for the torrents at risk (sorted by deadline; non-empty).
pub fn risk_message(risky: &[&HrEval], now: i64, tz: &dyn LocalTz) -> String {
    let tail = "Folosește „Oprește după seed” diseară.";
    if let [one] = risky {
        let exp = (one.expected / 3600.0).round() as i64;
        let on = if exp > 0 {
            format!("în programul obișnuit PC-ul mai stă ~{}", hours_text(exp))
        } else {
            "în programul obișnuit PC-ul nu mai e pornit până atunci".to_string()
        };
        return format!(
            "{} mai are nevoie de {} de seed până {}; {on}. {tail}",
            one.title,
            hours_text(need_hours(one.need)),
            when_text(tz, one.deadline, now)
        );
    }
    let mut lines = vec![format!("{} FileList nu prind seed-ul la timp:", torrents_text(risky.len()))];
    for e in risky.iter().take(LIST_MAX) {
        lines.push(format!("• {}: mai are {}, până {}", e.title, hours_text(need_hours(e.need)), when_text(tz, e.deadline, now)));
    }
    if risky.len() > LIST_MAX {
        lines.push(format!("și încă {}.", risky.len() - LIST_MAX));
    }
    lines.push(tail.into());
    lines.join("\n")
}

/// Today's notification, if any: the at-risk torrents not yet notified today (once per
/// torrent per local day). Returns the message and the new `notified` map (`hash -> day`,
/// only today's entries are kept).
pub fn notify_plan(evals: &[HrEval], notified: &Map<String, Value>, now: i64, tz: &dyn LocalTz) -> Option<(String, Map<String, Value>)> {
    let today = local_date(tz, now);
    let fresh = by_deadline(evals.iter().filter(|e| e.at_risk && notified.get(&e.hash).and_then(Value::as_str) != Some(today.as_str())));
    if fresh.is_empty() {
        return None;
    }
    let mut out: Map<String, Value> =
        notified.iter().filter(|(_, d)| d.as_str() == Some(today.as_str())).map(|(h, d)| (h.clone(), d.clone())).collect();
    for e in &fresh {
        out.insert(e.hash.clone(), json!(today));
    }
    Some((risk_message(&fresh, now, tz), out))
}

/// The `/api/status` fields of one torrent.
pub fn eval_fields(e: Option<&HrEval>) -> [(&'static str, Value); 4] {
    match e {
        Some(e) => [
            ("hr_deadline", json!(e.deadline)),
            ("hr_need_hours", json!(need_hours(e.need))),
            ("hr_at_risk", json!(e.at_risk)),
            ("hr_missed", json!(e.missed)),
        ],
        None => [("hr_deadline", Value::Null), ("hr_need_hours", Value::Null), ("hr_at_risk", json!(false)), ("hr_missed", json!(false))],
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub const H: i64 = 3600;
    /// Romania in winter.
    pub const EET: FixedTz = FixedTz(2 * H);

    /// Unix time of a local (UTC+2) wall clock time.
    pub fn at(y: i64, m: u32, d: u32, hh: i64, mm: i64) -> i64 {
        days_from_civil(y, m, d) * 86_400 + hh * H + mm * 60 - 2 * H
    }

    /// Europe/Bucharest: UTC+2, UTC+3 from the last Sunday of March 01:00 UTC to the last
    /// Sunday of October 01:00 UTC.
    pub struct Bucharest;

    fn last_sunday(y: i64, m: u32) -> i64 {
        let last = days_from_civil(y, m, 31);
        last - (weekday(last) - 6).rem_euclid(7)
    }

    impl LocalTz for Bucharest {
        fn offset(&self, unix: i64) -> i64 {
            let (y, _, _) = civil_from_days(unix.div_euclid(86_400));
            let on = last_sunday(y, 3) * 86_400 + H;
            let off = last_sunday(y, 10) * 86_400 + H;
            if unix >= on && unix < off {
                3 * H
            } else {
                2 * H
            }
        }
    }

    fn sched() -> Schedule {
        Schedule::default()
    }

    fn exp_h(from: i64, to: i64, skip: bool) -> f64 {
        expected_secs(&sched(), &EET, from, to, skip) / 3600.0
    }

    #[test]
    fn civil_round_trip_and_weekdays() {
        for d in [-1000, 0, 1, 20_000, 20_787, 50_000] {
            let (y, m, dd) = civil_from_days(d);
            assert_eq!(days_from_civil(y, m, dd), d);
        }
        assert_eq!(weekday(days_from_civil(2026, 11, 29)), 6, "2026-11-29 is a Sunday");
        assert_eq!(weekday(days_from_civil(2026, 11, 30)), 0, "2026-11-30 is a Monday");
        assert_eq!(weekday(days_from_civil(2026, 12, 5)), 5);
        assert_eq!(local_date(&EET, at(2026, 11, 30, 1, 30)), "2026-11-30");
        assert_eq!(local_date(&EET, at(2026, 11, 30, 0, 0) - 1), "2026-11-29");
        assert_eq!(local_hm(&EET, at(2026, 11, 29, 23, 58)), "23:58");
    }

    #[test]
    fn parse_hm_cases() {
        assert_eq!(parse_hm("06:00"), Some(360));
        assert_eq!(parse_hm("24:00"), Some(1440));
        assert_eq!(parse_hm("9:30"), Some(570));
        for bad in ["24:01", "25:00", "12:60", "1200", "", "aa:bb", "12:5", "-1:00"] {
            assert_eq!(parse_hm(bad), None, "{bad}");
        }
    }

    #[test]
    fn schedule_weekday_and_weekend() {
        // Monday: 18:00-23:30 = 5.5 h; Saturday: 10:00-24:00 = 14 h.
        assert_eq!(exp_h(at(2026, 11, 30, 0, 0), at(2026, 12, 1, 0, 0), false), 5.5);
        assert_eq!(exp_h(at(2026, 12, 5, 0, 0), at(2026, 12, 6, 0, 0), false), 14.0);
        // A whole week: 5 × 5.5 + 2 × 14.
        assert_eq!(exp_h(at(2026, 11, 30, 0, 0), at(2026, 12, 7, 0, 0), false), 55.5);
    }

    #[test]
    fn schedule_partial_today_and_mid_window_deadline() {
        // Today's window counts only from now: Monday 20:00 -> 3.5 h left of tonight.
        assert_eq!(exp_h(at(2026, 11, 30, 20, 0), at(2026, 12, 1, 0, 0), false), 3.5);
        // After tonight's window: nothing more today.
        assert_eq!(exp_h(at(2026, 11, 30, 23, 45), at(2026, 12, 1, 0, 0), false), 0.0);
        // A deadline in the middle of a window: Saturday 10:00 -> 13:15.
        assert_eq!(exp_h(at(2026, 12, 4, 23, 0), at(2026, 12, 5, 13, 15), false), 0.5 + 3.25);
        // A window ending at 24:00 runs to midnight and no further.
        assert_eq!(exp_h(at(2026, 12, 5, 23, 0), at(2026, 12, 6, 9, 0), false), 1.0);
        // skip_current: the running window counts for nothing, the next ones fully.
        assert_eq!(exp_h(at(2026, 11, 30, 20, 0), at(2026, 12, 2, 0, 0), true), 5.5);
        assert_eq!(exp_h(at(2026, 11, 30, 17, 0), at(2026, 12, 1, 0, 0), true), 5.5, "a window still to come counts");
        // Empty and reversed ranges.
        assert_eq!(exp_h(at(2026, 11, 30, 20, 0), at(2026, 11, 30, 20, 0), false), 0.0);
        assert_eq!(exp_h(at(2026, 11, 30, 20, 0), at(2026, 11, 29, 20, 0), false), 0.0);
    }

    #[test]
    fn schedule_is_dst_safe() {
        let tz = Bucharest;
        let s = sched();
        // Sunday 2026-03-29: clocks go 03:00 -> 04:00. The 10:00-24:00 window is still 14 h
        // of real time, starting at 10:00 local = 07:00 UTC.
        let day = days_from_civil(2026, 3, 29);
        let from = day * 86_400 - 2 * H; // local midnight (UTC+2 before the change)
        let to = (day + 1) * 86_400 - 3 * H; // next local midnight (UTC+3)
        assert_eq!(expected_secs(&s, &tz, from, to, false) / 3600.0, 14.0);
        assert_eq!(local_to_unix(&tz, day * 86_400 + 10 * H), day * 86_400 + 7 * H);
        // Sunday 2026-10-25: 04:00 -> 03:00; the window is again 14 h at 08:00 UTC.
        let day = days_from_civil(2026, 10, 25);
        assert_eq!(local_to_unix(&tz, day * 86_400 + 10 * H), day * 86_400 + 8 * H);
        let from = day * 86_400 - 3 * H;
        let to = (day + 1) * 86_400 - 2 * H;
        assert_eq!(expected_secs(&s, &tz, from, to, false) / 3600.0, 14.0);
        // The day is 25 h long, but a week across it still sums window lengths.
        assert_eq!(expected_secs(&s, &tz, from - 5 * 86_400, to, false) / 3600.0, 4.0 * 5.5 + 14.0 + 14.0);
        // The next 06:00 across the spring change is 06:00 local (03:00 UTC).
        let mar = days_from_civil(2026, 3, 29);
        assert_eq!(next_local_time(&tz, mar * 86_400 - 2 * H + 60, 360), mar * 86_400 + 3 * H);
    }

    #[test]
    fn next_local_time_cases() {
        let now = at(2026, 11, 30, 1, 30);
        assert_eq!(next_local_time(&EET, now, 360), at(2026, 11, 30, 6, 0));
        assert_eq!(next_local_time(&EET, at(2026, 11, 30, 22, 0), 360), at(2026, 12, 1, 6, 0));
        // Exactly 06:00: the next one, tomorrow.
        assert_eq!(next_local_time(&EET, at(2026, 11, 30, 6, 0), 360), at(2026, 12, 1, 6, 0));
    }

    fn inp(hash: &str, title: &str, added: i64, seeded_h: f64, ratio: f64) -> HrInput {
        HrInput { hash: hash.into(), title: title.into(), added_on: added, seeded: seeded_h * 3600.0, ratio }
    }

    /// The real case: Lupin S01, added Sunday 2026-11-29 ~22:00, 1.4 h seeded at Monday 01:30.
    #[test]
    fn lupin_s01_real_numbers() {
        let s = Settings::default();
        let now = at(2026, 11, 30, 1, 30);
        let lupin = inp("aa", "Lupin S01", at(2026, 11, 29, 22, 0), 1.4, 0.05);
        let e = evaluate(&lupin, now, &s, &EET, false);
        assert_eq!(e.deadline, at(2026, 12, 6, 22, 0));
        assert!((e.need / 3600.0 - 47.6).abs() < 1e-9);
        // Mon-Fri 5 × 5.5 h + Saturday 14 h + Sunday 10:00-22:00 12 h = 53.5 h.
        assert_eq!(e.expected / 3600.0, 53.5);
        // 5.9 h to spare: fine on the usual evenings, not at risk (the 0.85 factor used to
        // flag every freshly downloaded torrent).
        assert!(!e.at_risk && !e.missed);
        assert_eq!(need_hours(e.need), 48);
        // Monday evening skipped: on Tuesday 01:30 only 48 h are left for 47.6 h: at risk.
        let tue = at(2026, 12, 1, 1, 30);
        let e = evaluate(&lupin, tue, &s, &EET, false);
        assert_eq!(e.expected / 3600.0, 48.0);
        assert!(e.at_risk && !e.missed);
        assert_eq!(
            risk_message(&[&e], tue, &EET),
            "Lupin S01 mai are nevoie de 48\u{a0}h de seed până duminică 22:00; în programul obișnuit PC-ul mai stă ~48\u{a0}h. \
             Folosește „Oprește după seed” diseară."
        );
        // 3 h to spare again (need 45 h or less) and it is caught up.
        let later = inp("aa", "Lupin S01", lupin.added_on, 4.01, 0.1);
        assert!(!evaluate(&later, at(2026, 12, 1, 4, 10), &s, &EET, true).at_risk);
        let not_yet = inp("aa", "Lupin S01", lupin.added_on, 3.99, 0.1);
        assert!(evaluate(&not_yet, at(2026, 12, 1, 4, 8), &s, &EET, true).at_risk);
    }

    /// The bug the owner saw: ratio torrents added Monday morning were "at risk" at once.
    #[test]
    fn fresh_torrents_are_not_at_risk() {
        let s = Settings::default();
        // Real numbers, Monday 2026-11-30 12:40: Marshals S02E08 added 10:42 (1.9 h seeded),
        // The Boy Who Stole Billions S01 added 12:24 (0.3 h).
        let now = at(2026, 11, 30, 12, 40);
        for (added, seeded) in [(at(2026, 11, 30, 10, 42), 1.9), (at(2026, 11, 30, 12, 24), 0.3)] {
            let e = evaluate(&inp("m", "M", added, seeded, 0.05), now, &s, &EET, false);
            assert_eq!(e.expected / 3600.0, 55.5);
            assert!(!e.at_risk, "{} h to spare", (e.expected - e.need) / 3600.0);
        }
        // Whenever in the week a torrent lands, a full week of evenings covers it.
        for h in 0..(7 * 24) {
            let added = at(2026, 11, 30, 0, 0) + h * 3600;
            let e = evaluate(&inp("m", "M", added, 0.0, 0.0), added, &s, &EET, false);
            assert!(!e.at_risk, "added {h} h after Monday 00:00");
        }
    }

    #[test]
    fn rule_edges() {
        let s = Settings::default();
        let now = at(2026, 11, 30, 1, 30);
        let added = at(2026, 11, 29, 22, 0);
        // Ratio 1: nothing needed, never at risk.
        let e = evaluate(&inp("a", "A", added, 0.0, 1.0), now, &s, &EET, false);
        assert_eq!((e.need, e.at_risk, e.missed), (0.0, false, false));
        // 49 h seeded: done.
        assert_eq!(evaluate(&inp("a", "A", added, 49.0, 0.0), now, &s, &EET, false).need, 0.0);
        // Added on Friday 00:00: plenty of evenings and a weekend before Friday 00:00 next week.
        let e = evaluate(&inp("a", "A", at(2026, 11, 27, 0, 0), 10.0, 0.0), at(2026, 11, 27, 0, 1), &s, &EET, false);
        assert_eq!(e.expected / 3600.0, 5.5 + 14.0 + 14.0 + 4.0 * 5.5);
        assert!(!e.at_risk, "39 h needed, 55.5 h expected: 16.5 h to spare");
        // Past the deadline with time owed: missed, not at risk (nothing to do).
        let e = evaluate(&inp("a", "A", at(2026, 11, 20, 0, 0), 10.0, 0.0), now, &s, &EET, false);
        assert!(e.missed && !e.at_risk);
        // Past the deadline but done: neither.
        let e = evaluate(&inp("a", "A", at(2026, 11, 20, 0, 0), 50.0, 0.0), now, &s, &EET, false);
        assert!(!e.missed && !e.at_risk);
        // A bad seeded figure is never flagged.
        assert_eq!(need_secs(f64::NAN, 0.0), 0.0);
        // A weird added_on far in the future walks at most MAX_DAYS days.
        let e = evaluate(&inp("a", "A", now + 400 * 86_400, 0.0, 0.0), now, &s, &EET, false);
        assert!(e.expected / 3600.0 <= (MAX_DAYS + 1) as f64 * 14.0);
    }

    #[test]
    fn settings_parse_and_clamp() {
        let d = settings_from(&|_| None);
        assert_eq!(d, Settings::default());
        assert_eq!((d.stop, d.cap_secs, d.margin_secs, d.enabled), (360, 12.0 * 3600.0, 3.0 * 3600.0, true));
        let cfg = json!({"enabled": false, "margin_hours": 40, "cap_hours": 40, "stop": "08:00",
                         "schedule": {"weekday": ["19:00", "23:00"], "weekend": ["00:00", "00:00"]}});
        let s = settings_from(&|k| cfg.get(k).cloned());
        assert_eq!((s.enabled, s.margin_secs, s.cap_secs, s.stop), (false, 24.0 * 3600.0, 12.0 * 3600.0, 480));
        let neg = json!({"margin_hours": -2, "safety": 0.85});
        assert_eq!(settings_from(&|k| neg.get(k).cloned()).margin_secs, 0.0, "the old `safety` key is ignored");
        assert_eq!(s.schedule.weekday, Some(Window { start: 19 * 60, end: 23 * 60 }));
        assert_eq!(s.schedule.weekend, None, "an empty window means off");
        let bad = json!({"stop": "24:00", "cap_hours": "x", "schedule": {"weekday": ["xx", "23:00"]}});
        let s = settings_from(&|k| bad.get(k).cloned());
        assert_eq!((s.stop, s.cap_secs, s.schedule.weekday), (360, 12.0 * 3600.0, Schedule::default().weekday));
        let low = json!({"cap_hours": 0.2});
        assert_eq!(settings_from(&|k| low.get(k).cloned()).cap_secs, 3600.0);
    }

    #[test]
    fn input_of_filters() {
        let cats = ["radarr", "sonarr", "ratio"];
        let t = json!({"hash": "AB", "name": "Lupin.S01.2160p.NF.WEB-DL.DDP5.1.H.265-GRP", "category": "Sonarr", "progress": 1,
                       "added_on": 1000, "seeding_time": 7200, "ratio": 0.2});
        let i = input_of(&t, None, &cats).unwrap();
        assert_eq!((i.hash.as_str(), i.title.as_str(), i.seeded, i.added_on), ("ab", "Lupin S01", 7200.0, 1000));
        assert_eq!(input_of(&t, Some(60.0), &cats).unwrap().seeded, 60.0, "the ledger wins");
        for (k, v) in [("progress", json!(0.99)), ("category", json!("other")), ("added_on", json!(0)), ("hash", json!(""))] {
            let mut x = t.clone();
            x[k] = v;
            assert!(input_of(&x, None, &cats).is_none(), "{k}");
        }
        let mut x = t.clone();
        x.as_object_mut().unwrap().remove("added_on");
        assert!(input_of(&x, None, &cats).is_none(), "no added_on: unknown, skipped");
    }

    #[test]
    fn notify_once_per_torrent_per_day() {
        let s = Settings::default();
        // Tuesday 01:30, Monday evening skipped: Lupin is at risk.
        let now = at(2026, 12, 1, 1, 30);
        let added = at(2026, 11, 29, 22, 0);
        let evals: Vec<HrEval> = [inp("aa", "Lupin S01", added, 1.4, 0.0), inp("bb", "Safe", added, 49.0, 0.0)]
            .iter()
            .map(|i| evaluate(i, now, &s, &EET, false))
            .collect();
        let (msg, map) = notify_plan(&evals, &Map::new(), now, &EET).unwrap();
        assert!(msg.starts_with("Lupin S01 mai are nevoie de 48"));
        assert_eq!(Value::Object(map.clone()), json!({"aa": "2026-12-01"}));
        // Same day: nothing more.
        assert!(notify_plan(&evals, &map, now + 3 * 3600, &EET).is_none());
        // Next day: again, and yesterday's markers are dropped.
        let (_, map2) = notify_plan(&evals, &map, at(2026, 12, 2, 19, 0), &EET).unwrap();
        assert_eq!(Value::Object(map2), json!({"aa": "2026-12-02"}));
        // Nothing at risk: nothing.
        assert!(notify_plan(&evals[1..], &Map::new(), now, &EET).is_none());
    }

    /// The owner can have many torrents: 30 of them, 7 at risk. One combined message names
    /// the 3 with the nearest deadline and "și încă 4"; the work stays one pass.
    #[test]
    fn thirty_torrents_several_at_risk() {
        let s = Settings::default();
        let now = at(2026, 11, 30, 1, 30);
        let mut inputs = Vec::new();
        for n in 0..30 {
            // 7 that have barely seeded since Sunday 20:00 (at risk: 51.5 h left for ~49 h),
            // the rest well seeded or by ratio.
            let (seeded, ratio) = if n < 7 { (n as f64 * 0.05, 0.0) } else if n % 2 == 0 { (49.5, 0.3) } else { (2.0, 1.4) };
            inputs.push(inp(&format!("{n:02}"), &format!("T{n:02}"), at(2026, 11, 29, 20, 0) + n as i64 * 60, seeded, ratio));
        }
        let evals: Vec<HrEval> = inputs.iter().map(|i| evaluate(i, now, &s, &EET, false)).collect();
        assert_eq!(evals.iter().filter(|e| e.at_risk).count(), 7);
        let (msg, map) = notify_plan(&evals, &Map::new(), now, &EET).unwrap();
        assert_eq!(map.len(), 7);
        let lines: Vec<&str> = msg.lines().collect();
        assert_eq!(lines[0], "7 torente FileList nu prind seed-ul la timp:");
        assert!(lines[1].starts_with("• T00: mai are 49\u{a0}h, până duminică 20:00"), "{}", lines[1]);
        assert!(lines[2].starts_with("• T01:") && lines[3].starts_with("• T02:"));
        assert_eq!(lines[4], "și încă 4.");
        assert_eq!(lines[5], "Folosește „Oprește după seed” diseară.");
        assert_eq!(lines.len(), 6);
    }

    #[test]
    fn words() {
        assert_eq!(torrents_text(1), "1 torent");
        assert_eq!(torrents_text(7), "7 torente");
        assert_eq!(torrents_text(20), "20 de torente");
        assert_eq!(torrents_text(101), "101 torente");
        assert_eq!(when_text(&EET, at(2026, 11, 30, 22, 0), at(2026, 11, 30, 1, 0)), "azi 22:00");
        assert_eq!(when_text(&EET, at(2026, 12, 1, 6, 0), at(2026, 11, 30, 23, 0)), "mâine 06:00");
        assert_eq!(need_hours(0.0), 0);
        assert_eq!(need_hours(1.0), 1);
        assert_eq!(need_hours(3600.0 * 5.2), 6);
    }

    #[test]
    fn system_tz_is_sane() {
        let now = crate::jobs::common::unix_now() as i64;
        let off = SystemTz.offset(now);
        assert!(off.abs() <= 14 * 3600 && off % 900 == 0, "{off}");
        assert_eq!(local_to_unix(&SystemTz, local_secs(&SystemTz, now)), now);
    }
}
