//! "Oprește după seed": keep the PC on overnight just long enough for the torrents the H&R
//! guard (`logic::hr_guard`) flags, then the normal 60 s shutdown.
//!
//! Armed from the power sheet (only while something is at risk) with a hard stop time
//! (06:00 by default; 06:00 / 08:00 / 10:00 in the sheet). Memory only like "după film": a
//! restart disarms it, and arming one disarms the other. Arming turns the monitors off at
//! once. Then the PC shuts down at the first of:
//!
//! - **caught up**: every torrent at risk at arm time is no longer at risk, counting only the
//!   scheduled windows still to come (tonight is over once the PC shuts down), or it reached
//!   need = 0, was deleted, or missed its deadline (nothing left to wait for);
//! - **hard stop**: the chosen local time;
//! - **cap**: 12 h after arming (`jobs.hr_guard.cap_hours` may only lower it);
//! - **no data**: no successful seed keeper tick for 30 min (qBittorrent down, ledger
//!   unreadable);
//! - **no progress**: no tracked torrent gained seeding time for 60 min (tracker or network
//!   down).
//!
//! None of these depends on how many torrents there are: more torrents never mean a longer
//! wait than the hard stop, the cap and the two stall rules allow. A Plex session that starts
//! playing disarms it (the owner is back); so does "Anulează". While armed, Windows' idle
//! sleep is held off (`ES_SYSTEM_REQUIRED` every Plex poll), never past the stop rules.

use crate::app::AppState;
use crate::logic::hr_guard::{self, HrReport, LocalTz, Settings};
use crate::logic::power::{is_local_player, is_tv_player, power_status};
use crate::log_info;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

/// No successful seed keeper tick for this long: stop.
pub const NO_DATA_S: f64 = 30.0 * 60.0;
/// No tracked torrent gained seeding time for this long: stop.
pub const NO_PROGRESS_S: f64 = 60.0 * 60.0;
/// Arming needs a seed keeper tick at most this old (the keeper runs every 5 min).
pub const REPORT_FRESH_S: f64 = 15.0 * 60.0;

/// One torrent the wait is for.
#[derive(Clone, Debug, PartialEq)]
pub struct Tracked {
    pub title: String,
    pub deadline: i64,
    pub seeded: f64,
    pub need: f64,
}

/// The armed state (memory only).
#[derive(Clone, Debug, PartialEq)]
pub struct AfterSeed {
    pub since: f64,
    /// The hard stop as chosen, `HH:MM`.
    pub until: String,
    pub stop_at: f64,
    pub cap_at: f64,
    /// The torrents at risk at arm time that still are, by hash.
    pub tracked: BTreeMap<String, Tracked>,
    /// Titles that caught up since arming.
    pub caught_up: Vec<String>,
    /// The time of the last seed keeper report seen.
    pub last_report: f64,
    /// The last time a tracked torrent gained seeding time (arm time at first).
    pub last_progress: f64,
    /// Session keys playing at the first Plex poll after arming (None until then).
    pub playing: Option<HashSet<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeedStop {
    /// Every tracked torrent is fine now (at least one caught up).
    CaughtUp,
    /// Every tracked torrent went away (deleted or missed): nothing to wait for.
    NothingLeft,
    HardStop,
    Cap,
    NoData,
    NoProgress,
}

impl SeedStop {
    pub fn log_text(self) -> &'static str {
        match self {
            SeedStop::CaughtUp => "the seed is caught up",
            SeedStop::NothingLeft => "nothing left to wait for",
            SeedStop::HardStop => "the hard stop time",
            SeedStop::Cap => "the 12 h cap",
            SeedStop::NoData => "no seed keeper data for 30 min",
            SeedStop::NoProgress => "no seeding progress for 60 min",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArmError {
    /// No seed keeper tick yet, or too old.
    NoData,
    NothingAtRisk,
}

/// Arm from the keeper's last report: track what is at risk now (the same rule the status
/// shows). `until` is minutes after local midnight (`label` its `HH:MM`).
pub fn arm(report: Option<&HrReport>, now: f64, until: i64, label: &str, s: &Settings, tz: &dyn LocalTz) -> Result<AfterSeed, ArmError> {
    let r = report.filter(|r| now - r.at <= REPORT_FRESH_S && r.at <= now + 60.0).ok_or(ArmError::NoData)?;
    let tracked: BTreeMap<String, Tracked> = r
        .inputs
        .iter()
        .map(|i| hr_guard::evaluate(i, now as i64, s, tz, false))
        .filter(|e| e.at_risk)
        .map(|e| (e.hash, Tracked { title: e.title, deadline: e.deadline, seeded: e.seeded, need: e.need }))
        .collect();
    if tracked.is_empty() {
        return Err(ArmError::NothingAtRisk);
    }
    Ok(AfterSeed {
        since: now,
        until: label.to_string(),
        stop_at: hr_guard::next_local_time(tz, now as i64, until) as f64,
        cap_at: now + s.cap_secs.min(hr_guard::MAX_CAP_HOURS * 3600.0),
        tracked,
        caught_up: Vec::new(),
        last_report: r.at,
        last_progress: now,
        playing: None,
    })
}

/// A new seed keeper report: drop what caught up, went away or missed its deadline; note
/// progress. Only scheduled windows still to come count (`skip_current`).
pub fn on_report(st: &mut AfterSeed, report: &HrReport, s: &Settings, tz: &dyn LocalTz) {
    if report.at < st.last_report {
        return;
    }
    let by: HashMap<&str, &hr_guard::HrInput> = report.inputs.iter().map(|i| (i.hash.as_str(), i)).collect();
    let now = report.at as i64;
    let mut progress = false;
    let hashes: Vec<String> = st.tracked.keys().cloned().collect();
    for h in hashes {
        let Some(i) = by.get(h.as_str()) else {
            st.tracked.remove(&h); // deleted, or no longer a completed FileList torrent
            continue;
        };
        let e = hr_guard::evaluate(i, now, s, tz, true);
        let Some(tr) = st.tracked.get_mut(&h) else { continue };
        if e.seeded > tr.seeded + 1.0 {
            progress = true;
        }
        if e.need <= 0.0 || (!e.missed && !e.at_risk) {
            st.caught_up.push(tr.title.clone());
            st.tracked.remove(&h);
        } else if e.missed {
            st.tracked.remove(&h);
        } else {
            tr.seeded = e.seeded;
            tr.need = e.need;
            tr.deadline = e.deadline;
        }
    }
    st.last_report = report.at;
    if progress {
        st.last_progress = report.at;
    }
}

/// Why to shut down now, if so. Every rule is a fixed time bound or "nothing left".
pub fn check(st: &AfterSeed, now: f64) -> Option<SeedStop> {
    if st.tracked.is_empty() {
        Some(if st.caught_up.is_empty() { SeedStop::NothingLeft } else { SeedStop::CaughtUp })
    } else if now >= st.stop_at {
        Some(SeedStop::HardStop)
    } else if now >= st.cap_at {
        Some(SeedStop::Cap)
    } else if now - st.last_report >= NO_DATA_S {
        Some(SeedStop::NoData)
    } else if now - st.last_progress >= NO_PROGRESS_S {
        Some(SeedStop::NoProgress)
    } else {
        None
    }
}

/// A Plex poll: true when a session (on the TV or this PC) started playing since the first
/// poll after arming, i.e. the owner is back: disarm.
pub fn playback(st: &mut AfterSeed, sessions: &[Value], own_ips: &HashSet<String>) -> bool {
    let now: HashSet<String> = sessions
        .iter()
        .filter(|s| s.get("state").and_then(Value::as_str) == Some("playing"))
        .filter(|s| {
            let a = s.get("address").and_then(Value::as_str);
            is_tv_player(a, own_ips) || is_local_player(a, own_ips)
        })
        .filter_map(|s| match s.get("key") {
            Some(Value::String(k)) if !k.is_empty() => Some(k.clone()),
            Some(Value::Number(n)) => Some(n.to_string()),
            _ => None,
        })
        .collect();
    match &mut st.playing {
        None => {
            st.playing = Some(now);
            false
        }
        // A session playing at the first poll may pause and resume; anything else playing is new.
        Some(known) => now.iter().any(|k| !known.contains(k)),
    }
}

/// The tracked torrents, nearest deadline first.
fn ordered(st: &AfterSeed) -> Vec<&Tracked> {
    let mut v: Vec<&Tracked> = st.tracked.values().collect();
    v.sort_by(|a, b| a.deadline.cmp(&b.deadline).then_with(|| a.title.cmp(&b.title)));
    v
}

/// "Lupin S01" or "Lupin S01 și încă 2".
fn names(titles: &[&str]) -> String {
    match titles {
        [] => String::new(),
        [one] => one.to_string(),
        [first, rest @ ..] => format!("{first} și încă {}", rest.len()),
    }
}

/// "(Lupin S01 mai are nevoie de 6 h)" / "(Lupin S01 mai are nevoie de 6 h, și încă 2)".
fn left_text(st: &AfterSeed) -> String {
    let o = ordered(st);
    let Some(first) = o.first() else { return String::new() };
    let more = if o.len() > 1 { format!(", și încă {}", o.len() - 1) } else { String::new() };
    format!(" ({} mai are nevoie de {}{more})", first.title, hr_guard::hours_text(hr_guard::need_hours(first.need)))
}

/// The ntfy text of the shutdown.
pub fn stop_message(st: &AfterSeed, why: SeedStop) -> String {
    let tail = "Anulează din Plex Couch.";
    let head = match why {
        SeedStop::CaughtUp => {
            let t: Vec<&str> = st.caught_up.iter().map(String::as_str).collect();
            format!("Seed-ul e la zi pentru {}, opresc PC-ul în 60 de secunde.", names(&t))
        }
        SeedStop::NothingLeft => "Nu mai am ce aștepta la seed (torent șters sau termen trecut), opresc PC-ul în 60 de secunde.".into(),
        SeedStop::HardStop => format!("Ora {}, opresc PC-ul în 60 de secunde{}.", st.until, left_text(st)),
        SeedStop::Cap => format!(
            "Au trecut {} de când aștept seed-ul, opresc PC-ul în 60 de secunde{}.",
            hr_guard::hours_text(((st.cap_at - st.since) / 3600.0).round() as i64),
            left_text(st)
        ),
        SeedStop::NoData => "qBittorrent nu răspunde de 30 de minute, opresc PC-ul în 60 de secunde.".into(),
        SeedStop::NoProgress => "Seed-ul n-a mai avansat de o oră (tracker sau rețea), opresc PC-ul în 60 de secunde.".into(),
    };
    format!("{head} {tail}")
}

/// The armed state as `/api/status` shows it (`power.after_seed`): the 3 nearest deadlines
/// and the count.
pub fn public(state: Option<&AfterSeed>) -> Value {
    let Some(s) = state else { return Value::Null };
    let list: Vec<Value> = ordered(s)
        .iter()
        .take(hr_guard::LIST_MAX)
        .map(|t| json!({"title": t.title, "need_hours": hr_guard::need_hours(t.need), "deadline": t.deadline}))
        .collect();
    json!({"armed": true, "until": s.until, "stop_at": s.stop_at as i64, "since": s.since as i64,
           "count": s.tracked.len(), "torrents": list})
}

// -- the app --------------------------------------------------------------------------------

fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `HH:MM` of minutes.
pub fn hm_label(minutes: i64) -> String {
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

/// The demo's fake wait (nothing runs in demo): Lupin S01, 30 h to go.
fn demo_state(now: f64, until: i64, label: &str, s: &Settings) -> AfterSeed {
    let mut tracked = BTreeMap::new();
    let need = crate::logic::demo::DEMO_NEED_HOURS as f64 * 3600.0;
    tracked.insert(
        "demo".to_string(),
        Tracked {
            title: crate::logic::demo::DEMO_AT_RISK.into(),
            deadline: crate::logic::demo::demo_lupin_deadline(now),
            seeded: hr_guard::NEED_SECONDS - need,
            need,
        },
    );
    AfterSeed {
        since: now,
        until: label.into(),
        stop_at: hr_guard::next_local_time(&hr_guard::SystemTz, now as i64, until) as f64,
        cap_at: now + s.cap_secs,
        tracked,
        caught_up: Vec::new(),
        last_report: now,
        last_progress: now,
        playing: None,
    }
}

/// POST /api/power/after-seed `{"until": "06:00"}`: `(status, body)`.
pub fn arm_after_seed(app: &Arc<AppState>, body: &serde_json::Map<String, Value>) -> (u16, Value) {
    let s = hr_guard::settings(app);
    let until = match body.get("until") {
        None | Some(Value::Null) => Some(s.stop),
        Some(Value::String(t)) => hr_guard::parse_hm(t).filter(|m| *m < 24 * 60),
        Some(_) => None,
    };
    let Some(until) = until else {
        return (400, json!({"error": "Ora de oprire nu e validă."}));
    };
    if app.actions.pending().is_some() {
        return (409, json!({"error": "Există deja o oprire programată."}));
    }
    if !s.enabled {
        return (409, json!({"error": "Paza de seed e oprită din configurare."}));
    }
    let label = hm_label(until);
    let now = crate::auth::session::now();
    let state = if app.demo {
        demo_state(now, until, &label, &s)
    } else {
        let report = lock(&app.hr_report).clone();
        match arm(report.as_ref(), now, until, &label, &s, &hr_guard::SystemTz) {
            Ok(st) => st,
            Err(ArmError::NoData) => {
                return (409, json!({"error": "Încă nu știu cum stă seed-ul. Mai încearcă peste câteva minute."}))
            }
            Err(ArmError::NothingAtRisk) => return (409, json!({"error": "Niciun torent nu e în risc acum."})),
        }
    };
    let n = state.tracked.len();
    crate::logic::power::install_after_seed(app, state);
    log_info!("after-seed shutdown armed (until {label}, {n} torrent(s))");
    crate::system::monitors::monitors_off(app.dry_run, "după seed");
    (200, json!({"ok": true, "power": power_status(app)}))
}

/// POST /api/power/after-seed/cancel: disarm (no notification); the new `power_status`.
pub fn cancel_after_seed(app: &AppState) -> Value {
    if lock(&app.after_seed).take().is_some() {
        log_info!("after-seed shutdown disarmed");
    }
    power_status(app)
}

/// After each successful seed keeper tick (with the guard's report).
pub fn on_keeper_report(app: &AppState, report: &HrReport, s: &Settings) {
    if let Some(st) = lock(&app.after_seed).as_mut() {
        on_report(st, report, s, &hr_guard::SystemTz);
    }
}

/// Every Plex poll (`sessions` None when Plex did not answer): playback disarms, the stop
/// rules start the normal 60 s shutdown once.
pub fn after_seed_poll(app: &AppState, sessions: Option<&[Value]>, now: f64) -> Option<SeedStop> {
    let (why, msg) = {
        let mut g = lock(&app.after_seed);
        let st = g.as_mut()?;
        if let Some(s) = sessions {
            if playback(st, s, &app.own_ips()) {
                *g = None;
                log_info!("after-seed shutdown disarmed: something started playing");
                return None;
            }
        }
        match check(st, now) {
            None => {
                crate::system::monitors::keep_system_awake(app.dry_run);
                return None;
            }
            Some(why) => {
                let msg = stop_message(st, why);
                *g = None;
                (why, msg)
            }
        }
    };
    log_info!("after-seed: {}, shutting down", why.log_text());
    if app.actions.power("shutdown").is_some() {
        app.notifier.send_async("Oprire după seed", &msg, None, Some(json!("high")));
    }
    Some(why)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logic::hr_guard::tests::{at, EET};
    use crate::logic::hr_guard::HrInput;

    const H: f64 = 3600.0;
    const M: f64 = 60.0;

    fn s() -> Settings {
        Settings::default()
    }

    fn lupin(seeded_h: f64) -> HrInput {
        HrInput { hash: "aa".into(), title: "Lupin S01".into(), added_on: at(2026, 11, 29, 17, 0), seeded: seeded_h * H, ratio: 0.05 }
    }

    fn report(t: i64, inputs: Vec<HrInput>) -> HrReport {
        HrReport { at: t as f64, inputs }
    }

    /// Armed Monday 2026-11-30 01:30 for Lupin S01 (1.4 h seeded, due Sunday 17:00), hard stop 06:00.
    fn armed() -> (AfterSeed, f64) {
        let now = at(2026, 11, 30, 1, 30) as f64;
        let r = report(at(2026, 11, 30, 1, 28), vec![lupin(1.4)]);
        (arm(Some(&r), now, 360, "06:00", &s(), &EET).unwrap(), now)
    }

    fn feed(st: &mut AfterSeed, t: f64, seeded_h: f64) {
        on_report(st, &report(t as i64, vec![lupin(seeded_h)]), &s(), &EET);
    }

    #[test]
    fn arm_tracks_what_is_at_risk() {
        let (st, now) = armed();
        assert_eq!(st.stop_at, at(2026, 11, 30, 6, 0) as f64);
        assert_eq!(st.cap_at, now + 12.0 * H);
        assert_eq!(st.tracked.len(), 1);
        assert_eq!(st.tracked["aa"].deadline, at(2026, 12, 6, 17, 0));
        assert_eq!(public(Some(&st)), json!({"armed": true, "until": "06:00", "stop_at": at(2026, 11, 30, 6, 0),
            "since": now as i64, "count": 1, "torrents": [{"title": "Lupin S01", "need_hours": 48, "deadline": at(2026, 12, 6, 17, 0)}]}));
        assert_eq!(check(&st, now), None);
        // Errors: no report, a stale one, nothing at risk.
        assert_eq!(arm(None, now, 360, "06:00", &s(), &EET), Err(ArmError::NoData));
        let old = report(now as i64 - 16 * 60, vec![lupin(1.4)]);
        assert_eq!(arm(Some(&old), now, 360, "06:00", &s(), &EET), Err(ArmError::NoData));
        let fine = report(now as i64, vec![lupin(40.0)]);
        assert_eq!(arm(Some(&fine), now, 360, "06:00", &s(), &EET), Err(ArmError::NothingAtRisk));
    }

    /// Lupin S01 due Sunday 17:00 (48.5 h of evenings left for 47.6 h): 3 h to spare again
    /// after ~2.1 h more (03:40), well before 06:00.
    #[test]
    fn stop_when_all_caught_up() {
        let (mut st, now) = armed();
        let mut t = now;
        let mut seeded = 1.4;
        loop {
            t += 5.0 * M;
            seeded += 5.0 / 60.0;
            feed(&mut st, t, seeded);
            if check(&st, t).is_some() {
                break;
            }
            assert!(t < now + 4.0 * H, "must stop long before the hard stop");
        }
        assert_eq!(check(&st, t), Some(SeedStop::CaughtUp));
        assert_eq!(t, at(2026, 11, 30, 3, 40) as f64);
        assert_eq!(stop_message(&st, SeedStop::CaughtUp), "Seed-ul e la zi pentru Lupin S01, opresc PC-ul în 60 de secunde. Anulează din Plex Couch.");
        // ratio 1 or 49 h also catch up
        let (mut st, now) = armed();
        on_report(&mut st, &report(now as i64 + 300, vec![HrInput { ratio: 1.0, ..lupin(1.5) }]), &s(), &EET);
        assert_eq!(check(&st, now + 300.0), Some(SeedStop::CaughtUp));
    }

    #[test]
    fn deleted_or_missed_leaves_nothing() {
        let (mut st, now) = armed();
        on_report(&mut st, &report(now as i64 + 300, vec![]), &s(), &EET);
        assert_eq!(check(&st, now + 300.0), Some(SeedStop::NothingLeft));
        // Armed an hour before the deadline: once it passes, missed, nothing to wait for.
        let late = HrInput { added_on: at(2026, 11, 23, 2, 30), ..lupin(1.0) };
        let t0 = at(2026, 11, 30, 1, 30);
        let mut st = arm(Some(&report(t0, vec![late.clone()])), t0 as f64, 360, "06:00", &s(), &EET).unwrap();
        on_report(&mut st, &report(t0 + 3700, vec![HrInput { seeded: 2.0 * H, ..late }]), &s(), &EET);
        assert_eq!(check(&st, t0 as f64 + 3700.0), Some(SeedStop::NothingLeft));
    }

    #[test]
    fn stop_at_the_hard_stop_time() {
        let (mut st, now) = armed();
        let mut t = now;
        let mut seeded = 1.4;
        // Slow seeding (1 min per 5 min): never caught up before 06:00.
        while t < at(2026, 11, 30, 6, 0) as f64 - 1.0 {
            assert_eq!(check(&st, t), None, "at {t}");
            t += 5.0 * M;
            seeded += 1.0 / 60.0;
            feed(&mut st, t, seeded);
        }
        assert_eq!(check(&st, at(2026, 11, 30, 6, 0) as f64), Some(SeedStop::HardStop));
        assert_eq!(
            stop_message(&st, SeedStop::HardStop),
            "Ora 06:00, opresc PC-ul în 60 de secunde (Lupin S01 mai are nevoie de 47\u{a0}h). Anulează din Plex Couch."
        );
        // 08:00 and 10:00 are the next such times; armed after 06:00 it is tomorrow's.
        let r = report(at(2026, 11, 30, 1, 28), vec![lupin(1.4)]);
        let eight = arm(Some(&r), now, 480, "08:00", &s(), &EET).unwrap();
        assert_eq!(eight.stop_at, at(2026, 11, 30, 8, 0) as f64);
        let r = report(at(2026, 11, 30, 23, 50), vec![lupin(1.4)]);
        let night = arm(Some(&r), at(2026, 11, 30, 23, 55) as f64, 600, "10:00", &s(), &EET).unwrap();
        assert_eq!(night.stop_at, at(2026, 12, 1, 10, 0) as f64);
    }

    /// The 12 h cap wins over a hard stop that is further away (armed 20:00 with "10:00").
    #[test]
    fn stop_at_the_12_h_cap() {
        let t0 = at(2026, 11, 30, 20, 0);
        let mut st = arm(Some(&report(t0, vec![lupin(1.4)])), t0 as f64, 600, "10:00", &s(), &EET).unwrap();
        assert_eq!(st.stop_at, at(2026, 12, 1, 10, 0) as f64);
        let mut t = t0 as f64;
        let mut seeded = 1.4;
        while t < t0 as f64 + 12.0 * H - 1.0 {
            assert_eq!(check(&st, t), None);
            t += 5.0 * M;
            seeded += 0.5 / 60.0;
            feed(&mut st, t, seeded);
        }
        assert_eq!(check(&st, t0 as f64 + 12.0 * H), Some(SeedStop::Cap));
        assert!(stop_message(&st, SeedStop::Cap).starts_with("Au trecut 12\u{a0}h de când aștept seed-ul, opresc PC-ul în 60 de secunde (Lupin S01"));
        // A config cap above 12 h is clamped; a lower one is kept.
        let big = Settings { cap_secs: 30.0 * H, ..s() };
        let st = arm(Some(&report(t0, vec![lupin(1.4)])), t0 as f64, 600, "10:00", &big, &EET).unwrap();
        assert_eq!(st.cap_at, t0 as f64 + 12.0 * H);
    }

    #[test]
    fn stop_when_qbittorrent_is_down_30_min() {
        let (mut st, now) = armed();
        feed(&mut st, now + 300.0, 1.5);
        // No more reports (the keeper's tick fails): 30 min after the last one.
        assert_eq!(check(&st, now + 300.0 + 30.0 * M - 1.0), None);
        assert_eq!(check(&st, now + 300.0 + 30.0 * M), Some(SeedStop::NoData));
        assert_eq!(stop_message(&st, SeedStop::NoData), "qBittorrent nu răspunde de 30 de minute, opresc PC-ul în 60 de secunde. Anulează din Plex Couch.");
    }

    #[test]
    fn stop_when_no_progress_60_min() {
        let (mut st, now) = armed();
        feed(&mut st, now + 300.0, 1.5); // progress at +5 min
        let mut t = now + 300.0;
        for _ in 0..13 {
            t += 5.0 * M;
            feed(&mut st, t, 1.5); // the tracker is down: the ledger stands still
        }
        assert_eq!(st.last_progress, now + 300.0);
        assert_eq!(check(&st, now + 300.0 + 60.0 * M - 1.0), None);
        assert_eq!(check(&st, now + 300.0 + 60.0 * M), Some(SeedStop::NoProgress));
        // An old report fed late changes nothing.
        let before = st.clone();
        feed(&mut st, now, 30.0);
        assert_eq!(st, before);
    }

    #[test]
    fn playback_disarms() {
        let own: HashSet<String> = ["192.168.0.10".to_string()].into_iter().collect();
        let (mut st, _) = armed();
        let tv = |k: &str, state: &str| json!({"key": k, "state": state, "address": "192.168.0.40"});
        // Already playing at the first poll (armed during a movie): not a new session.
        assert!(!playback(&mut st, &[tv("5", "playing")], &own));
        assert!(!playback(&mut st, &[tv("5", "paused")], &own));
        assert!(!playback(&mut st, &[tv("5", "playing")], &own), "the same session resumed");
        // A remote viewer is not the owner coming back.
        assert!(!playback(&mut st, &[json!({"key": "9", "state": "playing", "address": "85.120.10.1"})], &own));
        // A new session on the TV, or on this PC: disarm.
        assert!(playback(&mut st, &[tv("6", "playing")], &own));
        let (mut st, _) = armed();
        assert!(!playback(&mut st, &[], &own));
        assert!(playback(&mut st, &[json!({"key": "7", "state": "playing", "address": "127.0.0.1"})], &own));
    }

    /// 30 torrents, 7 at risk, seeding slowly: the wait still ends at the hard stop; with
    /// nothing gaining time it ends after 60 min; the count never stretches any bound.
    #[test]
    fn many_torrents_never_wait_longer() {
        let t0 = at(2026, 11, 30, 1, 30);
        let mk = |n: usize, extra_h: f64| -> Vec<HrInput> {
            (0..30)
                .map(|i| {
                    let (seeded, ratio) = if i < 7 { (1.0 + extra_h, 0.0) } else { (49.5, 0.2) };
                    HrInput { hash: format!("{i:02}"), title: format!("T{i:02}"), added_on: at(2026, 11, 29, 17, 0) + i as i64 * 60, seeded: seeded * H, ratio }
                })
                .take(n)
                .collect()
        };
        let mut st = arm(Some(&report(t0, mk(30, 0.0))), t0 as f64, 360, "06:00", &s(), &EET).unwrap();
        assert_eq!(st.tracked.len(), 7);
        let p = public(Some(&st));
        assert_eq!((p["count"].clone(), p["torrents"].as_array().unwrap().len()), (json!(7), 3));
        let mut t = t0 as f64;
        let mut extra = 0.0;
        while check(&st, t).is_none() {
            t += 5.0 * M;
            extra += 1.0 / 60.0;
            on_report(&mut st, &report(t as i64, mk(30, extra)), &s(), &EET);
            assert!(t <= st.since + 12.0 * H);
        }
        assert_eq!((check(&st, t), t), (Some(SeedStop::HardStop), at(2026, 11, 30, 6, 0) as f64));
        assert!(stop_message(&st, SeedStop::HardStop).contains("(T00 mai are nevoie de 48\u{a0}h, și încă 6)"));
        // Nothing gains time: 60 min, whatever the count.
        let mut st = arm(Some(&report(t0, mk(30, 0.0))), t0 as f64, 360, "06:00", &s(), &EET).unwrap();
        let mut t = t0 as f64;
        while check(&st, t).is_none() {
            t += 5.0 * M;
            on_report(&mut st, &report(t as i64, mk(30, 0.0)), &s(), &EET);
        }
        assert_eq!((check(&st, t), t), (Some(SeedStop::NoProgress), t0 as f64 + 60.0 * M));
    }

    // -- the app ---------------------------------------------------------------------------

    use crate::logic::testutil;

    async fn app_case() -> (Arc<AppState>, testutil::Fake) {
        let ntfy = testutil::serve(Arc::new(|_| testutil::json_answer(&json!({})))).await;
        let cfg = testutil::config(json!({"notifications": {"topic": "plexcouch-unit-test-topic-xyz", "server": ntfy.url}}));
        (testutil::app(cfg), ntfy)
    }

    /// A report of now, Lupin at risk under any schedule (49 h owed, deadline in 2 h).
    fn fresh_report(now: f64) -> HrReport {
        HrReport { at: now, inputs: vec![HrInput { added_on: now as i64 - 7 * 86_400 + 2 * 3600, ..lupin(0.0) }] }
    }

    /// Move the hard stop out of the way (the real clock could be near it).
    fn far_stop(app: &AppState, now: f64) {
        if let Some(st) = app.after_seed.lock().unwrap().as_mut() {
            st.stop_at = now + 10.0 * H;
        }
    }

    fn body(until: Value) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        m.insert("until".into(), until);
        m
    }

    #[tokio::test]
    async fn arm_cancel_and_route_errors() {
        crate::log::start_capture();
        let (app, ntfy) = app_case().await;
        assert_eq!(arm_after_seed(&app, &body(json!("06:00"))).0, 409, "no keeper report yet");
        *app.hr_report.lock().unwrap() = Some(fresh_report(crate::auth::session::now()));
        assert_eq!(arm_after_seed(&app, &body(json!("25:00"))).0, 400);
        assert_eq!(arm_after_seed(&app, &body(json!(6))).0, 400);
        assert_eq!(arm_after_seed(&app, &body(json!("24:00"))).0, 400);
        let (code, out) = arm_after_seed(&app, &serde_json::Map::new());
        assert_eq!(code, 200, "{out}");
        assert_eq!((out["power"]["after_seed"]["until"].clone(), out["power"]["after_seed"]["count"].clone()), (json!("06:00"), json!(1)));
        assert!(crate::log::captured().concat().contains("dry-run: monitors off (după seed)"));
        // Cancel: disarmed, nothing sent, no countdown.
        assert_eq!(cancel_after_seed(&app), Value::Null);
        assert!(app.actions.pending().is_none());
        assert_eq!(after_seed_poll(&app, Some(&[]), crate::auth::session::now() + 99.0 * H), None);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(ntfy.hits().is_empty());
        // A pending countdown refuses arming.
        app.actions.power("shutdown").unwrap();
        assert_eq!(arm_after_seed(&app, &body(json!("08:00"))).0, 409);
        app.actions.cancel_power();
    }

    #[tokio::test]
    async fn the_poll_fires_once_with_the_reason() {
        let (app, ntfy) = app_case().await;
        let now = crate::auth::session::now();
        *app.hr_report.lock().unwrap() = Some(fresh_report(now));
        assert_eq!(arm_after_seed(&app, &body(json!("10:00"))).0, 200);
        far_stop(&app, now);
        assert_eq!(after_seed_poll(&app, Some(&[]), now + 60.0), None);
        assert_eq!(after_seed_poll(&app, None, now + 30.0 * M + 1.0), Some(SeedStop::NoData));
        assert_eq!(after_seed_poll(&app, None, now + 31.0 * M), None, "fires once");
        assert_eq!(app.actions.pending().map(|p| p.kind), Some("shutdown".to_string()));
        testutil::wait_for(|| !ntfy.hits().is_empty()).await;
        let got = ntfy.hits().last().unwrap().json();
        assert_eq!(got["title"], json!("Oprire după seed"));
        assert_eq!(got["message"], json!("qBittorrent nu răspunde de 30 de minute, opresc PC-ul în 60 de secunde. Anulează din Plex Couch."));
        assert_eq!(power_status(&app)["after_seed"], Value::Null);
        app.actions.cancel_power();
    }

    #[tokio::test]
    async fn playback_disarms_through_the_poll() {
        let (app, _ntfy) = app_case().await;
        let now = crate::auth::session::now();
        *app.hr_report.lock().unwrap() = Some(fresh_report(now));
        assert_eq!(arm_after_seed(&app, &body(json!("06:00"))).0, 200);
        far_stop(&app, now);
        assert_eq!(after_seed_poll(&app, Some(&[]), now + 10.0), None);
        assert_eq!(power_status(&app)["after_seed"]["armed"], json!(true));
        let tv = [json!({"key": "1", "state": "playing", "address": "192.168.0.40"})];
        assert_eq!(after_seed_poll(&app, Some(&tv), now + 20.0), None);
        assert_eq!(power_status(&app), Value::Null, "disarmed");
        assert!(app.actions.pending().is_none());
    }

    /// Arming one disarms the other, also when both are armed at once from two threads.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn arm_race_with_after_movie() {
        use crate::logic::power::{install_after_movie, install_after_seed, AfterMovie};
        let (app, _ntfy) = app_case().await;
        let movie = AfterMovie { key: Some("5".into()), title: "Dune".into(), since: 0.0, progress: 10.0, seen: 0.0 };
        let (seed, _) = armed();
        install_after_movie(&app, movie.clone());
        install_after_seed(&app, seed.clone());
        assert!(app.after_movie.lock().unwrap().is_none() && app.after_seed.lock().unwrap().is_some());
        install_after_movie(&app, movie.clone());
        assert!(app.after_movie.lock().unwrap().is_some() && app.after_seed.lock().unwrap().is_none());
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let (a, m, s) = (app.clone(), movie.clone(), seed.clone());
                std::thread::spawn(move || {
                    for n in 0..500 {
                        if (i + n) % 2 == 0 {
                            install_after_movie(&a, m.clone());
                        } else {
                            install_after_seed(&a, s.clone());
                        }
                        let both = {
                            let gm = a.after_movie.lock().unwrap();
                            let gs = a.after_seed.lock().unwrap();
                            gm.is_some() && gs.is_some()
                        };
                        assert!(!both, "both armed");
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let armed_count = usize::from(app.after_movie.lock().unwrap().is_some()) + usize::from(app.after_seed.lock().unwrap().is_some());
        assert_eq!(armed_count, 1);
    }

    #[tokio::test]
    async fn demo_only_fakes_the_state() {
        let app = testutil::app_with(testutil::config(json!({})), crate::app::AppOptions { demo: true, ..Default::default() });
        let (code, out) = arm_after_seed(&app, &body(json!("08:00")));
        assert_eq!(code, 200);
        let a = &out["power"]["after_seed"];
        assert_eq!((a["until"].clone(), a["torrents"][0]["title"].clone(), a["torrents"][0]["need_hours"].clone()),
                   (json!("08:00"), json!("Lupin S01"), json!(30)));
        assert!(app.actions.pending().is_none());
    }
}
