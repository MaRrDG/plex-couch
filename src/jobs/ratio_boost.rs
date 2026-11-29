//! Ratio boost, every 60 minutes, first run 6 minutes after start (**off and dry-run by
//! default**): keeps a few freshly uploaded **freeleech** FileList torrents seeding in
//! qBittorrent to raise the FileList ratio, each for `seed_hours` after it completed, then
//! deletes it with its files.
//!
//! The PC is behind CGNAT: it can only upload to connectable peers, so the value is in fresh
//! torrents with many leechers and few seeders, never in popular old ones. Freeleech is
//! mandatory (the download does not count, the upload does); anything else would lower the
//! ratio.
//!
//! ## Each tick
//! 1. The qBittorrent torrents in the job's category (`ratio`; never any other one, and the
//!    job refuses to run with the category `radarr` / `sonarr`): a complete one whose
//!    `seeding_time` reached `seed_hours` is deleted with its files ("Am terminat seed-ul
//!    pentru rație: <name> — ai urcat X,X GB"); an incomplete one added at least `stall_hours`
//!    ago is deleted with its files too ("Am renunțat la <name> (rație): nu s-a descărcat în
//!    24 h").
//! 2. While fewer than `max_active` remain: the newest 100 releases of the FileList indexer
//!    in Prowlarr (`GET /api/v1/search?query=&indexerIds=<id>&type=search&limit=100`; the id
//!    from `indexer_id`, else the indexer whose name contains "FileList"). A candidate is a
//!    torrent with the `freeleech` flag, at most `max_age_hours` old, `min_size_gb` to
//!    `max_size_gb`, at least one seeder and `min_leechers` leechers, and a score
//!    `leechers / (seeders + 1)` (doubled with `doubleupload`) of at least `min_score`. Not a
//!    title already in qBittorrent (any category, compared letters and digits only) nor a guid
//!    grabbed before (`state.local.json` key `ratio_boost.grabbed`, guid -> unix time, kept 7
//!    days). Highest score first (then more leechers, then newer).
//! 3. Disk guard: the free space of the save path's drive minus the release size must stay at
//!    least `min_free_gb`; the best candidate that fits is taken, none fitting is logged.
//! 4. At most ONE is added per tick: `POST /api/v2/torrents/add` with Prowlarr's
//!    `downloadUrl`, the category, `savepath` and the tag `plex-couch-ratio` (the category is
//!    created first if missing). "Am luat la seed pentru rație: <titlu> (X,X GB, L leecheri /
//!    S seederi)".
//!
//! Prowlarr's `downloadUrl` carries its API key: it goes only into the qBittorrent form body
//! and is never logged. Dry-run (`jobs.ratio_boost.dry_run`, default true, or the global
//! `app.dry_run`): only GETs; what would be added or deleted is logged once.
//!
//! ## Event mode
//! FileList sometimes runs a site-wide event ("GLOBAL FREELEECH IS ACTIVE", "GLOBAL DOUBLE
//! UPLOAD IS ACTIVE") that Prowlarr's per-release flags do not show. The user switches it on
//! from the phone (`POST /api/ratio/event` `{hours, freeleech, double_upload}`, 1-168 h; `POST
//! /api/ratio/event/stop` ends it early); it is kept in `state.local.json` as
//! `ratio_boost.event` `{started, until, freeleech, double_upload}` (unix seconds), so it
//! survives a restart, and it simply stops counting at `until` (the next run clears it). While
//! it runs: up to `event_max_active` (7, never fewer than `max_active`) torrents, a global
//! freeleech accepts releases without the `freeleech` flag, and a global double upload doubles
//! every score (a double upload alone keeps the freeleech requirement). When it ends nothing
//! is deleted early: the extra torrents seed out their `seed_hours`, and nothing new is taken
//! until fewer than `max_active` remain. Switching it on wakes the job at once.
//!
//! Config (`jobs.ratio_boost`, all optional): `enabled` (false), `dry_run` (true),
//! `max_active` (3), `event_max_active` (7), `min_size_gb` (3), `max_size_gb` (30),
//! `max_age_hours` (6), `min_leechers` (5), `min_score` (0.25), `seed_hours` (48),
//! `stall_hours` (24), `min_free_gb` (100), `category` ("ratio"), `save_path` (`<downloads
//! root>\<category>`, the root being `jobs.seed_keeper.downloads_root`), `indexer_id` (auto).
//! Sizes are GiB.

use crate::app::AppState;
use crate::jobs::common::{free_bytes, job_bool, job_cfg, job_str, parse_iso_utc, unix_now, Quiet};
use crate::jobs::Stop;
use crate::services::qbit_jobs::QbitJobs;
use crate::log_info;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const INTERVAL: Duration = Duration::from_secs(60 * 60);
pub const FIRST_RUN: Duration = Duration::from_secs(6 * 60);
pub const JOB: &str = "ratio_boost";
/// `state.local.json` key.
pub const STATE_KEY: &str = "ratio_boost";
/// The qBittorrent tag on every torrent the job adds.
pub const TAG: &str = "plex-couch-ratio";
/// How many of the indexer's newest releases are read.
pub const LIMIT: u32 = 100;
/// Grabbed guids are remembered this long.
pub const GRABBED_KEEP_SECS: i64 = 7 * 86_400;
/// Categories that belong to Radarr / Sonarr: the job never runs with one of them.
const RESERVED: [&str; 2] = ["radarr", "sonarr"];
const GIB: f64 = 1_073_741_824.0;

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    /// The job's own `dry_run` or the global one.
    pub dry_run: bool,
    /// The torrents seeding at once (during an event, see [`effective`]).
    pub max_active: usize,
    pub event_max_active: usize,
    /// Every release counts as freeleech / double upload (a FileList event, see [`effective`]).
    pub assume_freeleech: bool,
    pub assume_double_upload: bool,
    pub min_size: i64,
    pub max_size: i64,
    pub max_age_hours: f64,
    pub min_leechers: i64,
    pub min_score: f64,
    pub seed_secs: i64,
    pub stall_secs: i64,
    pub min_free: u64,
    pub category: String,
    pub save_path: String,
    pub indexer_id: Option<i64>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            enabled: false,
            dry_run: true,
            max_active: 3,
            event_max_active: 7,
            assume_freeleech: false,
            assume_double_upload: false,
            min_size: gib(3.0),
            max_size: gib(30.0),
            max_age_hours: 6.0,
            min_leechers: 5,
            min_score: 0.25,
            seed_secs: 48 * 3600,
            stall_secs: 24 * 3600,
            min_free: gib(100.0) as u64,
            category: "ratio".into(),
            save_path: "D:\\Media\\Downloads\\ratio".into(),
            indexer_id: None,
        }
    }
}

fn gib(n: f64) -> i64 {
    (n * GIB).round() as i64
}

/// A non-negative finite number setting.
fn num(app: &AppState, key: &str, default: f64) -> f64 {
    job_cfg(app, JOB, key).and_then(|v| v.as_f64()).filter(|n| n.is_finite() && *n >= 0.0).unwrap_or(default)
}

pub fn settings(app: &AppState) -> Settings {
    let d = Settings::default();
    let category = job_str(app, JOB, "category", &d.category).trim().to_string();
    let root = job_str(app, "seed_keeper", "downloads_root", "D:\\Media\\Downloads");
    let default_save = format!("{}\\{category}", root.trim_end_matches(['\\', '/']));
    Settings {
        enabled: job_bool(app, JOB, "enabled", d.enabled),
        dry_run: job_bool(app, JOB, "dry_run", d.dry_run) || app.dry_run,
        max_active: num(app, "max_active", d.max_active as f64) as usize,
        event_max_active: num(app, "event_max_active", d.event_max_active as f64) as usize,
        assume_freeleech: false,
        assume_double_upload: false,
        min_size: gib(num(app, "min_size_gb", 3.0)),
        max_size: gib(num(app, "max_size_gb", 30.0)),
        max_age_hours: num(app, "max_age_hours", d.max_age_hours),
        min_leechers: num(app, "min_leechers", d.min_leechers as f64) as i64,
        min_score: num(app, "min_score", d.min_score),
        seed_secs: (num(app, "seed_hours", 48.0) * 3600.0).round() as i64,
        stall_secs: (num(app, "stall_hours", 24.0) * 3600.0).round() as i64,
        min_free: gib(num(app, "min_free_gb", 100.0)) as u64,
        save_path: job_str(app, JOB, "save_path", &default_save),
        category,
        indexer_id: job_cfg(app, JOB, "indexer_id").and_then(|v| v.as_i64()).filter(|n| *n > 0),
    }
}

// -- event mode ---------------------------------------------------------------------------

/// The longest event that can be set (hours).
pub const EVENT_MAX_HOURS: f64 = 168.0;

/// A FileList site-wide event, set from the phone, kept in `state.local.json` as
/// `ratio_boost.event` (unix seconds).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Event {
    pub started: i64,
    pub until: i64,
    pub freeleech: bool,
    pub double_upload: bool,
}

impl Event {
    /// Still running at `now` (and about something).
    pub fn active(&self, now: i64) -> bool {
        now < self.until && (self.freeleech || self.double_upload)
    }

    pub fn to_json(&self) -> Value {
        json!({"started": self.started, "until": self.until, "freeleech": self.freeleech, "double_upload": self.double_upload})
    }

    /// `{started, until, freeleech, double_upload}`; `until` is required.
    pub fn from_json(v: &Value) -> Option<Event> {
        let until = v.get("until").and_then(Value::as_i64)?;
        let flag = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
        Some(Event { started: v.get("started").and_then(Value::as_i64).unwrap_or(0), until, freeleech: flag("freeleech"), double_upload: flag("double_upload") })
    }
}

/// `ratio_boost.event` from the state (running or not).
pub fn event_of(v: Option<&Value>) -> Option<Event> {
    v.and_then(|s| s.get("event")).and_then(Event::from_json)
}

/// The settings in force at `now`: during an active event, `event_max_active` torrents (never
/// fewer than `max_active`) and the event's freeleech / double upload for every release
/// (pure). An ended or missing event changes nothing.
pub fn effective(mut cfg: Settings, ev: Option<&Event>, now: i64) -> Settings {
    if let Some(e) = ev.filter(|e| e.active(now)) {
        cfg.max_active = cfg.max_active.max(cfg.event_max_active);
        cfg.assume_freeleech = e.freeleech;
        cfg.assume_double_upload = e.double_upload;
    }
    cfg
}

/// The job and the routes edit the `ratio_boost` state object under this lock, so a grab
/// never drops an event set at the same time (and the other way round).
static STATE_LOCK: Mutex<()> = Mutex::new(());

/// Load, change and save the `ratio_boost` state object (the other keys stay). An unreadable
/// state file is left alone: Err with its error type.
fn edit_state(app: &AppState, f: impl FnOnce(&mut Map<String, Value>)) -> Result<(), &'static str> {
    let _g = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let all = app.state_file.try_load()?;
    let mut obj = all.get(STATE_KEY).and_then(Value::as_object).cloned().unwrap_or_default();
    f(&mut obj);
    let mut m = Map::new();
    m.insert(STATE_KEY.into(), Value::Object(obj));
    app.state_file.update(m);
    Ok(())
}

/// Wakes the job's loop (an event was switched on).
static WAKE: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// The running event at `now`, if any (an unreadable state file means none).
pub fn current_event(app: &AppState, now: i64) -> Option<Event> {
    event_of(app.state_file.load().get(STATE_KEY)).filter(|e| e.active(now))
}

/// `/api/status` `ratio_boost` and the answer of the event routes: `{enabled, dry_run,
/// max_active, event_max_active, event: null | {started, until, freeleech, double_upload,
/// max_active}}` (`event.max_active` = the limit while it runs).
pub fn api_view(app: &AppState, now: i64) -> Value {
    let cfg = settings(app);
    let ev = if app.demo { Some(demo_event(now)) } else { current_event(app, now) };
    view(&cfg, ev.as_ref(), app.demo || cfg.enabled, now)
}

fn view(cfg: &Settings, ev: Option<&Event>, enabled: bool, now: i64) -> Value {
    let event = ev.filter(|e| e.active(now)).map(|e| {
        let mut j = e.to_json();
        j["max_active"] = json!(cfg.max_active.max(cfg.event_max_active));
        j
    });
    json!({"enabled": enabled, "dry_run": cfg.dry_run, "max_active": cfg.max_active,
           "event_max_active": cfg.event_max_active.max(cfg.max_active), "event": event})
}

/// The fixed demo event: both flags, 26 h in, 22 h left.
pub fn demo_event(now: i64) -> Event {
    Event { started: now - 26 * 3600, until: now + 22 * 3600, freeleech: true, double_upload: true }
}

/// A valid `POST /api/ratio/event` body: `hours` 1-168, `freeleech` / `double_upload` JSON
/// booleans (missing = false), at least one of them true. Err is the Romanian message.
pub fn parse_event(body: &Map<String, Value>, now: i64) -> Result<Event, &'static str> {
    let flag = |k: &str| match body.get(k) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err("Cerere invalidă."),
    };
    let (freeleech, double_upload) = (flag("freeleech")?, flag("double_upload")?);
    let hours = body.get("hours").and_then(Value::as_f64).ok_or("Cerere invalidă.")?;
    if !hours.is_finite() || !(1.0..=EVENT_MAX_HOURS).contains(&hours) {
        return Err("Durata trebuie să fie între 1 oră și 7 zile.");
    }
    if !freeleech && !double_upload {
        return Err("Alege freeleech, double upload sau amândouă.");
    }
    Ok(Event { started: now, until: now + (hours * 3600.0).round() as i64, freeleech, double_upload })
}

/// `POST /api/ratio/event`: validate, save, wake the job. Demo: nothing is saved.
pub fn api_event_start(app: &AppState, body: &Map<String, Value>, now: i64) -> (u16, Value) {
    let ev = match parse_event(body, now) {
        Ok(e) => e,
        Err(msg) => return (400, json!({"error": msg})),
    };
    if app.demo {
        return (200, json!({"ok": true, "demo": true, "ratio_boost": api_view(app, now)}));
    }
    if !settings(app).enabled {
        return (409, json!({"error": "Rația automată e oprită (jobs.ratio_boost.enabled)."}));
    }
    if let Err(t) = edit_state(app, |o| {
        o.insert("event".into(), ev.to_json());
    }) {
        crate::log_warning!("ratio boost: cannot save the event, the state file is unreadable ({t})");
        return (500, json!({"error": "Nu pot salva evenimentul (state.local.json e stricat)."}));
    }
    log_info!(
        "ratio boost: FileList event on for {:.0} h (freeleech {}, double upload {})",
        (ev.until - ev.started) as f64 / 3600.0,
        ev.freeleech,
        ev.double_upload
    );
    WAKE.notify_one();
    (200, json!({"ok": true, "ratio_boost": api_view(app, now)}))
}

/// `POST /api/ratio/event/stop`: forget the event (fine when there is none). Demo: nothing
/// is saved.
pub fn api_event_stop(app: &AppState, now: i64) -> (u16, Value) {
    if app.demo {
        return (200, json!({"ok": true, "demo": true, "ratio_boost": api_view(app, now)}));
    }
    let mut had = false;
    if let Err(t) = edit_state(app, |o| had = o.remove("event").is_some()) {
        crate::log_warning!("ratio boost: cannot clear the event, the state file is unreadable ({t})");
        return (500, json!({"error": "Nu pot opri evenimentul (state.local.json e stricat)."}));
    }
    if had {
        log_info!("ratio boost: FileList event stopped");
    }
    (200, json!({"ok": true, "ratio_boost": api_view(app, now)}))
}

// -- qBittorrent side ---------------------------------------------------------------------

/// The fields of a qBittorrent torrent the job uses.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Torrent {
    pub hash: String,
    pub name: String,
    pub category: String,
    pub progress: f64,
    /// Seconds seeded (qBittorrent's `seeding_time`).
    pub seeding_time: i64,
    pub added_on: i64,
    pub uploaded: i64,
    pub size: i64,
}

impl Torrent {
    pub fn from_json(t: &Value) -> Torrent {
        let s = |k: &str| t.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let i = |k: &str| t.get(k).and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))).unwrap_or(0);
        Torrent {
            hash: s("hash"),
            name: s("name"),
            category: s("category"),
            progress: t.get("progress").and_then(Value::as_f64).unwrap_or(0.0),
            seeding_time: i("seeding_time"),
            added_on: i("added_on"),
            uploaded: i("uploaded"),
            size: i("size"),
        }
    }

    pub fn complete(&self) -> bool {
        self.progress >= 1.0
    }
}

/// Why a torrent of the category goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expiry {
    /// Complete and seeded `seed_hours`.
    Seeded,
    /// Still incomplete `stall_hours` after it was added.
    Stalled,
}

/// What happens to one torrent of the job's category at `now` (pure).
pub fn expiry(t: &Torrent, now: i64, cfg: &Settings) -> Option<Expiry> {
    if t.complete() {
        (t.seeding_time >= cfg.seed_secs).then_some(Expiry::Seeded)
    } else {
        (t.added_on > 0 && now - t.added_on >= cfg.stall_secs).then_some(Expiry::Stalled)
    }
}

/// Room for one more torrent.
pub fn has_slot(active: usize, max_active: usize) -> bool {
    active < max_active
}

// -- Prowlarr side ------------------------------------------------------------------------

/// One release that may be grabbed. `Debug` leaves out the download URL (it carries the
/// Prowlarr key).
#[derive(Clone, PartialEq)]
pub struct Release {
    pub guid: String,
    pub title: String,
    pub size: i64,
    pub age_hours: f64,
    pub seeders: i64,
    pub leechers: i64,
    /// Double upload: its own flag or a FileList event.
    pub double_upload: bool,
    /// The event made the difference (no own freeleech flag, or double upload only from it).
    pub by_event: bool,
    pub score: f64,
    pub download_url: String,
}

impl std::fmt::Debug for Release {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Release")
            .field("guid", &self.guid)
            .field("title", &self.title)
            .field("size", &self.size)
            .field("score", &self.score)
            .finish_non_exhaustive()
    }
}

/// Why a release is not a candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reject {
    NotTorrent,
    NotFreeleech,
    /// guid, title, download URL, size, age, seeders or leechers missing.
    Incomplete,
    TooOld,
    TooSmall,
    TooBig,
    NoSeeders,
    FewLeechers,
    LowScore,
}

fn flags(r: &Value) -> Vec<String> {
    r.get("indexerFlags")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_ascii_lowercase).collect())
        .unwrap_or_default()
}

/// `leechers / (seeders + 1)`, doubled with double upload.
pub fn score(seeders: i64, leechers: i64, double_upload: bool) -> f64 {
    let s = leechers.max(0) as f64 / (seeders.max(0) as f64 + 1.0);
    if double_upload {
        s * 2.0
    } else {
        s
    }
}

/// One Prowlarr release against the rules (pure; `now` for a release without `ageHours`).
pub fn evaluate(r: &Value, now: i64, cfg: &Settings) -> Result<Release, Reject> {
    let text = |k: &str| r.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    let int = |k: &str| r.get(k).and_then(Value::as_i64);
    if !text("protocol").is_some_and(|p| p.eq_ignore_ascii_case("torrent")) {
        return Err(Reject::NotTorrent);
    }
    let fl = flags(r);
    let flag_free = fl.iter().any(|f| f == "freeleech");
    if !flag_free && !cfg.assume_freeleech {
        return Err(Reject::NotFreeleech);
    }
    let flag_double = fl.iter().any(|f| f == "doubleupload");
    let double_upload = flag_double || cfg.assume_double_upload;
    // Taken only thanks to the event (its flags would not have done it).
    let by_event = !flag_free || (double_upload && !flag_double);
    let age_hours = r
        .get("ageHours")
        .and_then(Value::as_f64)
        .or_else(|| text("publishDate").and_then(|d| parse_iso_utc(&d)).map(|t| (now - t) as f64 / 3600.0));
    let (Some(guid), Some(title), Some(download_url), Some(size), Some(age_hours), Some(seeders), Some(leechers)) =
        (text("guid"), text("title"), text("downloadUrl"), int("size"), age_hours, int("seeders"), int("leechers"))
    else {
        return Err(Reject::Incomplete);
    };
    if age_hours > cfg.max_age_hours {
        return Err(Reject::TooOld);
    }
    if size < cfg.min_size {
        return Err(Reject::TooSmall);
    }
    if size > cfg.max_size {
        return Err(Reject::TooBig);
    }
    if seeders < 1 {
        return Err(Reject::NoSeeders);
    }
    if leechers < cfg.min_leechers {
        return Err(Reject::FewLeechers);
    }
    let score = score(seeders, leechers, double_upload);
    if score < cfg.min_score {
        return Err(Reject::LowScore);
    }
    Ok(Release { guid, title, size, age_hours, seeders, leechers, double_upload, by_event, score, download_url })
}

/// A title in matching form: lower case, letters and digits only (`Show.S01E07` and
/// `Show S01E07` are the same).
pub fn norm_title(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Every candidate, best first: not a title in `present` (normalized, see [`norm_title`]),
/// not a guid in `grabbed`; by score, then leechers, then age (pure).
pub fn rank(releases: &[Value], present: &HashSet<String>, grabbed: &HashSet<String>, now: i64, cfg: &Settings) -> Vec<Release> {
    let mut out: Vec<Release> = releases
        .iter()
        .filter_map(|r| evaluate(r, now, cfg).ok())
        .filter(|r| !grabbed.contains(&r.guid) && !present.contains(&norm_title(&r.title)))
        .collect();
    out.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(b.leechers.cmp(&a.leechers))
            .then(a.age_hours.partial_cmp(&b.age_hours).unwrap_or(std::cmp::Ordering::Equal))
    });
    out
}

/// The free space minus `size` stays at least `min_free` (and `size` fits at all). Unknown
/// free space never fits.
pub fn disk_ok(free: Option<u64>, size: i64, min_free: u64) -> bool {
    free.and_then(|f| f.checked_sub(size.max(0) as u64)).is_some_and(|left| left >= min_free)
}

/// The best candidate that passes the disk guard.
pub fn first_fitting(ranked: &[Release], free: Option<u64>, min_free: u64) -> Option<&Release> {
    ranked.iter().find(|r| disk_ok(free, r.size, min_free))
}

/// The FileList indexer in Prowlarr's list: its name contains "filelist" (any case), an
/// enabled one first.
pub fn filelist_indexer(list: &[Value]) -> Option<i64> {
    let fl: Vec<&Value> = list
        .iter()
        .filter(|i| i.get("name").and_then(Value::as_str).is_some_and(|n| n.to_lowercase().contains("filelist")))
        .collect();
    let enabled = |i: &&&Value| i.get("enable").and_then(Value::as_bool).unwrap_or(true);
    fl.iter().find(enabled).or(fl.first()).and_then(|i| i.get("id").and_then(Value::as_i64))
}

/// `ratio_boost.grabbed` from the state: guid -> unix time.
pub fn grabbed_of(v: Option<&Value>) -> HashMap<String, i64> {
    v.and_then(|s| s.get("grabbed"))
        .and_then(Value::as_object)
        .map(|m| m.iter().filter_map(|(k, t)| t.as_i64().map(|t| (k.clone(), t))).collect())
        .unwrap_or_default()
}

/// `1.5` (logs) from bytes, in GiB like the other jobs.
fn gb(bytes: i64) -> String {
    format!("{:.1}", crate::json::py_round(bytes as f64 / GIB, 1))
}

/// `1,5` (the Romanian ntfy text).
fn gb_ro(bytes: i64) -> String {
    gb(bytes).replace('.', ",")
}

// -- the loop -----------------------------------------------------------------------------

pub type FreeSpace = Box<dyn Fn(&Path) -> Option<u64> + Send + Sync>;

pub struct Booster {
    pub qbit: QbitJobs,
    /// Free bytes on a path's drive (tests replace it).
    pub free: FreeSpace,
    quiet: Quiet,
    /// The FileList indexer id, once found.
    indexer: Option<i64>,
    /// The category is known to exist in qBittorrent.
    category_ready: bool,
}

impl Booster {
    pub fn new(app: &AppState) -> Booster {
        Booster {
            qbit: QbitJobs::new(app.services.qbittorrent.c.clone()),
            free: Box::new(|p: &Path| free_bytes(p)),
            quiet: Quiet::default(),
            indexer: None,
            category_ready: false,
        }
    }
}

/// Sleep `d`, or less when an event is switched on. True if the app is stopping.
async fn wait(stop: &mut Stop, d: Duration) -> bool {
    tokio::select! {
        s = stop.sleep(d) => s,
        _ = WAKE.notified() => stop.is_stopped(),
    }
}

/// Start the loop.
pub fn spawn(app: Arc<AppState>, mut stop: Stop) {
    tokio::spawn(async move {
        if wait(&mut stop, FIRST_RUN).await {
            return;
        }
        let mut b = Booster::new(&app);
        loop {
            tick(&app, &mut b, unix_now() as i64).await;
            if wait(&mut stop, INTERVAL).await {
                return;
            }
        }
    });
}

/// One run at `now` (unix seconds).
pub async fn tick(app: &AppState, b: &mut Booster, now: i64) {
    let base = settings(app);
    if !base.enabled {
        return;
    }
    // The FileList event, if one is set: an ended one is cleared (once) and changes nothing.
    let ev = app.state_file.try_load().ok().and_then(|m| event_of(m.get(STATE_KEY)));
    if let Some(e) = ev.filter(|e| !e.active(now)) {
        if edit_state(app, |o| {
            o.remove("event");
        })
        .is_ok()
        {
            log_info!("ratio boost: the FileList event ended (freeleech {}, double upload {})", e.freeleech, e.double_upload);
        }
    }
    let cfg = effective(base, ev.as_ref(), now);
    match ev.filter(|e| e.active(now)) {
        Some(e) => b.quiet.info(
            "event",
            format!(
                "ratio boost: FileList event until {} (freeleech {}, double upload {}): up to {} torrents",
                e.until, e.freeleech, e.double_upload, cfg.max_active
            ),
        ),
        None => {
            if b.quiet.clear("event") {
                log_info!("ratio boost: no FileList event any more, back to {} torrents", cfg.max_active);
            }
        }
    }
    if cfg.category.is_empty() || RESERVED.contains(&cfg.category.to_ascii_lowercase().as_str()) {
        b.quiet.warn("category", format!("ratio boost: category '{}' is not allowed (Radarr/Sonarr own it), nothing done", cfg.category));
        return;
    }
    let torrents = match b.qbit.torrents().await {
        Ok(t) => {
            if b.quiet.clear("qbit") {
                log_info!("ratio boost: qBittorrent reachable again");
            }
            t
        }
        Err(e) => {
            b.quiet.warn("qbit", format!("ratio boost: qBittorrent failed, nothing done: {e}"));
            return;
        }
    };
    let mut active = 0;
    for t in torrents.iter().map(Torrent::from_json).filter(|t| t.category == cfg.category) {
        let gone = match expiry(&t, now, &cfg) {
            Some(e) => remove(app, b, &cfg, &t, e).await,
            None => false,
        };
        if !gone {
            active += 1;
        }
    }
    if has_slot(active, cfg.max_active) {
        grab(app, b, &cfg, &torrents, now).await;
    }
}

/// Delete one expired torrent with its files. True if it is gone (or would be, in dry-run).
async fn remove(app: &AppState, b: &mut Booster, cfg: &Settings, t: &Torrent, e: Expiry) -> bool {
    let why = match e {
        Expiry::Seeded => format!("seeded {:.1} h, uploaded {} GB", t.seeding_time as f64 / 3600.0, gb(t.uploaded)),
        Expiry::Stalled => format!("not complete after {:.0} h ({:.0} %)", cfg.stall_secs as f64 / 3600.0, t.progress * 100.0),
    };
    let key = format!("rm-{}", t.hash);
    if cfg.dry_run {
        b.quiet.info(&key, format!("ratio boost (dry-run): would delete '{}' with its files ({why})", t.name));
        return true;
    }
    if let Err(err) = b.qbit.delete_with_files(&t.hash).await {
        b.quiet.warn(&key, format!("ratio boost: deleting '{}' failed, kept: {err}", t.name));
        return false;
    }
    b.quiet.clear(&key);
    log_info!("ratio boost: deleted '{}' with its files ({why})", t.name);
    let msg = match e {
        Expiry::Seeded => format!("Am terminat seed-ul pentru rație: {} — ai urcat {} GB", t.name, gb_ro(t.uploaded)),
        Expiry::Stalled => {
            format!("Am renunțat la {} (rație): nu s-a descărcat în {:.0} h", t.name, cfg.stall_secs as f64 / 3600.0)
        }
    };
    app.notifier.send("Rație", &msg, Some(vec!["arrow_up".into()]), None, crate::services::ntfy::TIMEOUT).await;
    true
}

/// Add the best candidate, if any.
async fn grab(app: &AppState, b: &mut Booster, cfg: &Settings, torrents: &[Value], now: i64) {
    let mut grabbed = match app.state_file.try_load() {
        Ok(m) => {
            b.quiet.clear("state");
            grabbed_of(m.get(STATE_KEY))
        }
        Err(t) => {
            b.quiet.warn("state", format!("ratio boost: the state file is unreadable ({t}), nothing added"));
            return;
        }
    };
    let id = match (cfg.indexer_id, b.indexer) {
        (Some(id), _) | (None, Some(id)) => id,
        (None, None) => match app.services.prowlarr.indexers().await {
            Ok(list) => match filelist_indexer(&list) {
                Some(id) => {
                    b.quiet.clear("indexer");
                    b.indexer = Some(id);
                    id
                }
                None => {
                    b.quiet.warn("indexer", "ratio boost: no FileList indexer in Prowlarr (set jobs.ratio_boost.indexer_id)".into());
                    return;
                }
            },
            Err(e) => {
                b.quiet.warn("indexer", format!("ratio boost: Prowlarr indexers failed: {e}"));
                return;
            }
        },
    };
    let releases = match app.services.prowlarr.latest(id, LIMIT).await {
        Ok(r) => {
            b.quiet.clear("prowlarr");
            r
        }
        Err(e) => {
            b.quiet.warn("prowlarr", format!("ratio boost: Prowlarr search failed: {e}"));
            return;
        }
    };
    let present: HashSet<String> =
        torrents.iter().filter_map(|t| t.get("name").and_then(Value::as_str)).map(norm_title).collect();
    let ranked = rank(&releases, &present, &grabbed.keys().cloned().collect(), now, cfg);
    if ranked.is_empty() {
        b.quiet.clear("space");
        return;
    }
    let free = (b.free)(Path::new(&cfg.save_path));
    let Some(r) = first_fitting(&ranked, free, cfg.min_free).cloned() else {
        let free = free.map(|f| gb(f as i64)).unwrap_or_else(|| "unknown".into());
        b.quiet.info(
            "space",
            format!(
                "ratio boost: {} candidate(s) skipped: not enough free space on {} ({free} GB free, {} GB must stay free)",
                ranked.len(),
                cfg.save_path,
                gb(cfg.min_free as i64)
            ),
        );
        return;
    };
    b.quiet.clear("space");
    let what = format!(
        "'{}' ({} GB, {} leechers / {} seeders, score {:.2}{}{}, {:.1} h old)",
        r.title,
        gb(r.size),
        r.leechers,
        r.seeders,
        r.score,
        if r.double_upload { ", double upload" } else { "" },
        if r.by_event { ", FileList event" } else { "" },
        r.age_hours
    );
    if cfg.dry_run {
        b.quiet.info("dry-add", format!("ratio boost (dry-run): would add {what}"));
        return;
    }
    if !b.category_ready {
        match b.qbit.categories().await {
            Ok(c) if c.contains(&cfg.category) => b.category_ready = true,
            Ok(_) => match b.qbit.create_category(&cfg.category, &cfg.save_path).await {
                Ok(()) => {
                    log_info!("ratio boost: created the qBittorrent category '{}' ({})", cfg.category, cfg.save_path);
                    b.category_ready = true;
                }
                Err(e) => {
                    b.quiet.warn("add", format!("ratio boost: creating the category '{}' failed: {e}", cfg.category));
                    return;
                }
            },
            Err(e) => {
                b.quiet.warn("add", format!("ratio boost: qBittorrent categories failed: {e}"));
                return;
            }
        }
    }
    if let Err(e) = b.qbit.add_url(&r.download_url, &cfg.category, &cfg.save_path, TAG).await {
        b.quiet.warn("add", format!("ratio boost: adding '{}' failed: {e}", r.title));
        return;
    }
    b.quiet.clear("add");
    grabbed.insert(r.guid.clone(), now);
    grabbed.retain(|_, t| now - *t < GRABBED_KEEP_SECS);
    if let Err(t) = edit_state(app, |o| {
        o.insert("grabbed".into(), json!(grabbed));
    }) {
        b.quiet.warn("state", format!("ratio boost: the state file is unreadable ({t}), the grab of '{}' is not remembered", r.title));
    }
    log_info!("ratio boost: added {what}");
    let msg = format!(
        "Am luat la seed pentru rație: {} ({} GB, {} leecheri / {} seederi{}{})",
        r.title,
        gb_ro(r.size),
        r.leechers,
        r.seeders,
        if r.double_upload { ", double upload" } else { "" },
        if r.by_event { ", eveniment FileList" } else { "" }
    );
    app.notifier.send("Rație", &msg, Some(vec!["arrow_up".into()]), None, crate::services::ntfy::TIMEOUT).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::testutil::{app, fake, ok, status, Fake, Req};
    use std::sync::Mutex;

    const NOW: i64 = 1_800_000_000;
    const HOUR: i64 = 3600;
    const GB: i64 = 1_073_741_824;
    const SECRET: &str = "prowlarr-secret-key-xyz";

    fn cfg() -> Settings {
        Settings { enabled: true, dry_run: false, ..Settings::default() }
    }

    /// A release that passes every rule (5 GiB, 10 leechers / 3 seeders, 1 h old).
    fn rel(guid: &str, title: &str) -> Value {
        json!({"guid": guid, "ageHours": 1.0, "size": 5 * GB, "indexerId": 1, "title": title,
               "publishDate": "2027-01-15T07:00:00Z",
               "downloadUrl": format!("http://127.0.0.1:9696/1/download?apikey={SECRET}&link=abc&file={title}"),
               "indexerFlags": ["internal", "freeleech"], "seeders": 3, "leechers": 10, "protocol": "torrent"})
    }

    fn with(mut r: Value, k: &str, v: Value) -> Value {
        r[k] = v;
        r
    }

    #[test]
    fn every_rule_rejects() {
        let c = cfg();
        let ev = |r: Value| evaluate(&r, NOW, &c).map(|_| ());
        assert_eq!(ev(rel("a", "A")), Ok(()));
        assert_eq!(ev(with(rel("a", "A"), "indexerFlags", json!(["internal"]))), Err(Reject::NotFreeleech));
        assert_eq!(ev(with(rel("a", "A"), "indexerFlags", json!(["doubleupload"]))), Err(Reject::NotFreeleech));
        assert_eq!(ev(with(rel("a", "A"), "indexerFlags", json!(["FreeLeech"]))), Ok(()), "case-insensitive");
        assert_eq!(ev(with(rel("a", "A"), "protocol", json!("usenet"))), Err(Reject::NotTorrent));
        assert_eq!(ev(with(rel("a", "A"), "ageHours", json!(6.5))), Err(Reject::TooOld));
        assert_eq!(ev(with(rel("a", "A"), "ageHours", json!(6.0))), Ok(()));
        assert_eq!(ev(with(rel("a", "A"), "size", json!(2 * GB))), Err(Reject::TooSmall));
        assert_eq!(ev(with(rel("a", "A"), "size", json!(31 * GB))), Err(Reject::TooBig));
        assert_eq!(ev(with(rel("a", "A"), "leechers", json!(4))), Err(Reject::FewLeechers));
        assert_eq!(ev(with(rel("a", "A"), "seeders", json!(0))), Err(Reject::NoSeeders));
        // 5 leechers / 30 seeders: 5 / 31 = 0.16 < 0.25.
        let low = with(with(rel("a", "A"), "seeders", json!(30)), "leechers", json!(5));
        assert_eq!(ev(low), Err(Reject::LowScore));
        assert_eq!(ev(with(rel("a", "A"), "downloadUrl", json!(""))), Err(Reject::Incomplete));
        // No ageHours: the publish date decides.
        let mut r = rel("a", "A");
        r.as_object_mut().unwrap().remove("ageHours");
        r["publishDate"] = json!("2027-01-15T00:00:00Z");
        let t = parse_iso_utc("2027-01-15T00:00:00Z").unwrap();
        assert!(evaluate(&r, t + 2 * HOUR, &c).is_ok());
        assert_eq!(evaluate(&r, t + 7 * HOUR, &c).map(|_| ()), Err(Reject::TooOld));
    }

    #[test]
    fn double_upload_doubles_the_score() {
        let c = cfg();
        // 5 leechers / 30 seeders = 0.16: too low, doubled 0.32 passes.
        let low = with(with(rel("a", "A"), "seeders", json!(30)), "leechers", json!(5));
        assert_eq!(evaluate(&low, NOW, &c).map(|_| ()), Err(Reject::LowScore));
        let du = with(low, "indexerFlags", json!(["freeleech", "doubleupload"]));
        let r = evaluate(&du, NOW, &c).unwrap();
        assert!(r.double_upload);
        assert!((r.score - 10.0 / 31.0).abs() < 1e-9, "{}", r.score);
        assert_eq!(score(3, 10, false), 2.5);
        assert_eq!(score(3, 10, true), 5.0);
    }

    #[test]
    fn rank_excludes_present_and_grabbed_and_puts_the_best_first() {
        let c = cfg();
        let releases = vec![
            rel("g1", "Low.Show.S01E01"),
            with(rel("g2", "Best.Show.S01E02"), "leechers", json!(40)),
            with(rel("g3", "Present.Show.S01E03"), "leechers", json!(80)),
            with(rel("g4", "Grabbed.Show.S01E04"), "leechers", json!(90)),
            with(rel("g5", "Not.Free"), "indexerFlags", json!([])),
            with(with(rel("g6", "Same.Score.More.Leechers"), "leechers", json!(80)), "seeders", json!(7)),
        ];
        let present: HashSet<String> = [norm_title("present show s01e03")].into();
        let grabbed: HashSet<String> = ["g4".to_string()].into();
        let ranked = rank(&releases, &present, &grabbed, NOW, &c);
        let guids: Vec<&str> = ranked.iter().map(|r| r.guid.as_str()).collect();
        // g2: 40/4 = 10; g6: 80/8 = 10 with more leechers first; g1: 2.5.
        assert_eq!(guids, ["g6", "g2", "g1"]);
        assert_eq!(norm_title("Kyoufu.Collector.S01E07-playWEB"), "kyoufucollectors01e07playweb");
        assert!(format!("{:?}", ranked[0]).find(SECRET).is_none(), "Debug hides the download URL");
    }

    #[test]
    fn disk_guard() {
        let min = 100 * GB as u64;
        assert!(disk_ok(Some(110 * GB as u64), 10 * GB, min));
        assert!(!disk_ok(Some(110 * GB as u64), 11 * GB, min));
        assert!(!disk_ok(None, 1, min), "unknown free space never fits");
        assert!(!disk_ok(Some(GB as u64), 5 * GB, 0) && disk_ok(Some(5 * GB as u64), 5 * GB, 0));
        let c = cfg();
        let ranked = rank(&[with(rel("big", "Big"), "size", json!(20 * GB)), rel("small", "Small")], &HashSet::new(), &HashSet::new(), NOW, &c);
        assert_eq!(ranked.len(), 2);
        // Only the 5 GB one fits in 108 GB free with 100 GB kept.
        let fit = first_fitting(&ranked, Some(108 * GB as u64), min).map(|r| r.guid.clone());
        assert_eq!(fit.as_deref(), Some("small"));
        assert!(first_fitting(&ranked, Some(101 * GB as u64), min).is_none());
    }

    #[test]
    fn expiry_rules() {
        let c = cfg();
        let t = |progress: f64, seeding: i64, added: i64| Torrent { progress, seeding_time: seeding, added_on: added, ..Torrent::default() };
        assert_eq!(expiry(&t(1.0, 48 * HOUR, NOW - 100 * HOUR), NOW, &c), Some(Expiry::Seeded));
        assert_eq!(expiry(&t(1.0, 48 * HOUR - 1, NOW - 100 * HOUR), NOW, &c), None, "complete but not seeded long enough");
        assert_eq!(expiry(&t(0.5, 0, NOW - 24 * HOUR), NOW, &c), Some(Expiry::Stalled));
        assert_eq!(expiry(&t(0.99, 0, NOW - 23 * HOUR), NOW, &c), None, "still downloading, young");
        assert_eq!(expiry(&t(0.5, 0, 0), NOW, &c), None, "no added_on: kept");
        assert!(has_slot(2, 3) && !has_slot(3, 3) && !has_slot(4, 3) && !has_slot(0, 0));
    }

    #[test]
    fn indexer_by_name() {
        let l = json!([{"id": 4, "name": "Other"}, {"id": 7, "name": "FileList.io", "enable": false}, {"id": 1, "name": "filelist", "enable": true}]);
        assert_eq!(filelist_indexer(l.as_array().unwrap()), Some(1));
        let l = json!([{"id": 7, "name": "FILELIST", "enable": false}]);
        assert_eq!(filelist_indexer(l.as_array().unwrap()), Some(7));
        assert_eq!(filelist_indexer(&[json!({"id": 3, "name": "Nyaa"})]), None);
    }

    #[tokio::test]
    async fn settings_defaults() {
        let (a, _d) = app("http://127.0.0.1:9", false, json!({}));
        let s = settings(&a);
        assert_eq!(s, Settings::default());
        assert_eq!(s.save_path, "D:\\Media\\Downloads\\ratio");
        let (a, _d) = app(
            "http://127.0.0.1:9",
            true,
            json!({"jobs": {"seed_keeper": {"downloads_root": "E:\\Dl\\"}, "ratio_boost": {"enabled": true, "dry_run": false,
                   "max_active": 2, "seed_hours": 72, "indexer_id": 5, "category": "boost", "min_size_gb": 1.5}}}),
        );
        let s = settings(&a);
        assert!(s.enabled && s.dry_run, "the global dry-run wins");
        assert_eq!((s.max_active, s.seed_secs, s.indexer_id), (2, 72 * HOUR, Some(5)));
        assert_eq!((s.category.as_str(), s.save_path.as_str()), ("boost", "E:\\Dl\\boost"));
        assert_eq!(s.min_size, GB * 3 / 2);
        assert_eq!((gb(GB * 3 / 2), gb_ro(GB * 3 / 2)), ("1.5".to_string(), "1,5".to_string()));
        assert_eq!(s.event_max_active, 7);
        let (a, _d) = app("http://127.0.0.1:9", false, json!({"jobs": {"ratio_boost": {"event_max_active": 10}}}));
        assert_eq!(settings(&a).event_max_active, 10);
    }

    // -- event mode ---------------------------------------------------------------------------

    fn ev(freeleech: bool, double_upload: bool) -> Event {
        Event { started: NOW - HOUR, until: NOW + 47 * HOUR, freeleech, double_upload }
    }

    #[test]
    fn no_event_changes_nothing() {
        let c = cfg();
        assert_eq!(effective(c.clone(), None, NOW), c);
        let plain = with(rel("a", "A"), "indexerFlags", json!([]));
        let free = rel("b", "B");
        assert_eq!(evaluate(&plain, NOW, &effective(c.clone(), None, NOW)).map(|_| ()), Err(Reject::NotFreeleech));
        let r = evaluate(&free, NOW, &effective(c.clone(), None, NOW)).unwrap();
        assert!(!r.double_upload && !r.by_event);
        assert_eq!(r.score, 2.5);
    }

    #[test]
    fn freeleech_event_takes_releases_without_the_flag() {
        let c = effective(cfg(), Some(&ev(true, false)), NOW);
        assert!(c.assume_freeleech && !c.assume_double_upload);
        let plain = with(rel("a", "A"), "indexerFlags", json!(["internal"]));
        let r = evaluate(&plain, NOW, &c).unwrap();
        assert!(r.by_event && !r.double_upload);
        assert_eq!(r.score, 2.5, "no double upload: the score stays");
        // A release that already has the flag is not "by the event".
        assert!(!evaluate(&rel("b", "B"), NOW, &c).unwrap().by_event);
        // The other rules still apply.
        assert_eq!(evaluate(&with(plain, "leechers", json!(4)), NOW, &c).map(|_| ()), Err(Reject::FewLeechers));
    }

    #[test]
    fn double_upload_event_alone_keeps_the_freeleech_rule_and_doubles() {
        let c = effective(cfg(), Some(&ev(false, true)), NOW);
        assert!(!c.assume_freeleech && c.assume_double_upload);
        let plain = with(rel("a", "A"), "indexerFlags", json!([]));
        assert_eq!(evaluate(&plain, NOW, &c).map(|_| ()), Err(Reject::NotFreeleech));
        let r = evaluate(&rel("b", "B"), NOW, &c).unwrap();
        assert!(r.double_upload && r.by_event);
        assert_eq!(r.score, 5.0);
        // 5 / 31 = 0.16 is too low alone, doubled 0.32 passes.
        let low = with(with(rel("c", "C"), "seeders", json!(30)), "leechers", json!(5));
        assert!(evaluate(&low, NOW, &c).is_ok());
        // Both: a release without flags is taken, its score doubled.
        let both = effective(cfg(), Some(&ev(true, true)), NOW);
        let r = evaluate(&plain, NOW, &both).unwrap();
        assert!(r.double_upload && r.by_event && r.score == 5.0);
    }

    #[test]
    fn event_max_active_while_it_runs_and_an_ended_event_is_ignored() {
        let c = cfg();
        assert_eq!(effective(c.clone(), Some(&ev(true, true)), NOW).max_active, 7);
        assert_eq!(effective(c.clone(), Some(&ev(false, true)), NOW).max_active, 7);
        let ended = Event { until: NOW, ..ev(true, true) };
        assert!(!ended.active(NOW) && ended.active(NOW - 1));
        assert_eq!(effective(c.clone(), Some(&ended), NOW), c);
        let nothing = ev(false, false);
        assert_eq!(effective(c.clone(), Some(&nothing), NOW), c, "an event about nothing changes nothing");
        // Never fewer than max_active.
        let big = Settings { max_active: 9, ..cfg() };
        assert_eq!(effective(big, Some(&ev(true, false)), NOW).max_active, 9);
        assert!(has_slot(6, effective(c.clone(), Some(&ev(true, true)), NOW).max_active));
        assert!(!has_slot(7, effective(c, Some(&ev(true, true)), NOW).max_active));
    }

    #[test]
    fn event_json_round_trip_and_parse() {
        let e = ev(true, false);
        assert_eq!(Event::from_json(&e.to_json()), Some(e));
        assert_eq!(event_of(Some(&json!({"grabbed": {}, "event": e.to_json()}))), Some(e));
        assert_eq!(event_of(Some(&json!({"grabbed": {}}))), None);
        assert_eq!(event_of(Some(&json!({"event": {"freeleech": true}}))), None, "until is required");
        let body = |v: Value| v.as_object().unwrap().clone();
        let p = parse_event(&body(json!({"hours": 48, "freeleech": true, "double_upload": true})), NOW).unwrap();
        assert_eq!(p, Event { started: NOW, until: NOW + 48 * HOUR, freeleech: true, double_upload: true });
        assert_eq!(parse_event(&body(json!({"hours": 1.5, "double_upload": true})), NOW).unwrap().until, NOW + 5400);
        assert!(parse_event(&body(json!({"hours": 168, "freeleech": true})), NOW).is_ok());
        for bad in [json!({"hours": 0.5, "freeleech": true}), json!({"hours": 169, "freeleech": true})] {
            assert_eq!(parse_event(&body(bad), NOW), Err("Durata trebuie să fie între 1 oră și 7 zile."));
        }
        assert_eq!(parse_event(&body(json!({"hours": 24, "freeleech": false})), NOW), Err("Alege freeleech, double upload sau amândouă."));
        for bad in [json!({"freeleech": true}), json!({"hours": "24", "freeleech": true}), json!({"hours": 24, "freeleech": "yes"})] {
            assert_eq!(parse_event(&body(bad), NOW), Err("Cerere invalidă."));
        }
    }

    #[tokio::test]
    async fn event_routes_save_keep_grabbed_and_clear() {
        let (a, _d) = app("http://127.0.0.1:9", false, json!({"jobs": {"ratio_boost": {"enabled": true}}}));
        let mut m = Map::new();
        m.insert(STATE_KEY.into(), json!({"grabbed": {"FileList-1": NOW}}));
        a.state_file.update(m);
        let body = json!({"hours": 48, "freeleech": true, "double_upload": false}).as_object().unwrap().clone();
        let (code, out) = api_event_start(&a, &body, NOW);
        assert_eq!(code, 200, "{out}");
        assert_eq!(out["ratio_boost"]["event"], json!({"started": NOW, "until": NOW + 48 * HOUR, "freeleech": true,
                                                       "double_upload": false, "max_active": 7}));
        assert_eq!((out["ratio_boost"]["enabled"].clone(), out["ratio_boost"]["max_active"].clone()), (json!(true), json!(3)));
        let st = a.state_file.load();
        assert_eq!(grabbed_of(st.get(STATE_KEY)).get("FileList-1"), Some(&NOW), "grabbed is kept");
        assert_eq!(current_event(&a, NOW).map(|e| e.until), Some(NOW + 48 * HOUR));
        assert_eq!(current_event(&a, NOW + 48 * HOUR), None, "ended");
        assert_eq!(api_view(&a, NOW + 48 * HOUR)["event"], Value::Null);
        let (code, out) = api_event_stop(&a, NOW);
        assert_eq!((code, out["ratio_boost"]["event"].clone()), (200, Value::Null));
        let st = a.state_file.load();
        assert!(st[STATE_KEY].get("event").is_none() && grabbed_of(st.get(STATE_KEY)).len() == 1);
        assert_eq!(api_event_stop(&a, NOW).0, 200, "stopping twice is fine");
        let (code, out) = api_event_start(&a, &json!({"hours": 0}).as_object().unwrap().clone(), NOW);
        assert_eq!((code, out["error"].clone()), (400, json!("Durata trebuie să fie între 1 oră și 7 zile.")));
        // The job is off: refused, nothing saved.
        let (off, _d2) = app("http://127.0.0.1:9", false, json!({}));
        assert_eq!(api_event_start(&off, &body, NOW).0, 409);
        assert!(off.state_file.load().get(STATE_KEY).is_none());
        assert_eq!(api_view(&off, NOW)["enabled"], json!(false));
    }

    #[tokio::test]
    async fn event_routes_in_demo_save_nothing() {
        use crate::logic::testutil as lt;
        let a = lt::app_with(lt::config(json!({})), crate::app::AppOptions { demo: true, ..Default::default() });
        let body = json!({"hours": 24, "freeleech": true}).as_object().unwrap().clone();
        let (code, out) = api_event_start(&a, &body, NOW);
        assert_eq!((code, out["demo"].clone()), (200, json!(true)));
        assert_eq!(api_event_stop(&a, NOW).0, 200);
        assert!(a.state_file.load().is_empty());
        let v = api_view(&a, NOW);
        assert_eq!((v["enabled"].clone(), v["event"]["until"].clone()), (json!(true), json!(NOW + 22 * HOUR)));
    }

    // -- the tick against a fake qBittorrent + Prowlarr + ntfy --------------------------------

    struct World {
        torrents: Mutex<Vec<Value>>,
        releases: Mutex<Vec<Value>>,
        categories: Mutex<Value>,
    }

    fn qt(hash: &str, name: &str, cat: &str, progress: f64, seeding: i64, added: i64) -> Value {
        json!({"hash": hash, "name": name, "category": cat, "progress": progress, "seeding_time": seeding,
               "added_on": added, "completion_on": added + 600, "uploaded": 12 * GB, "size": 5 * GB})
    }

    fn world(torrents: Vec<Value>, releases: Vec<Value>) -> Arc<World> {
        Arc::new(World {
            torrents: Mutex::new(torrents),
            releases: Mutex::new(releases),
            categories: Mutex::new(json!({"radarr": {}, "sonarr": {}})),
        })
    }

    async fn serve(w: Arc<World>) -> Fake {
        fake(move |r: &Req| {
            let p = r.path.as_str();
            match (r.method.as_str(), p.split('?').next().unwrap_or("")) {
                ("GET", "/api/v2/torrents/info") => ok(json!(w.torrents.lock().unwrap().clone())),
                ("GET", "/api/v2/torrents/categories") => ok(w.categories.lock().unwrap().clone()),
                ("POST", "/api/v2/torrents/createCategory") | ("POST", "/api/v2/torrents/delete") => (200, String::new(), vec![]),
                ("POST", "/api/v2/torrents/add") => (200, "Ok.".into(), vec![]),
                ("GET", "/api/v1/indexer") => ok(json!([{"id": 9, "name": "Nyaa"}, {"id": 1, "name": "FileList", "enable": true}])),
                ("GET", "/api/v1/search") => {
                    if r.header("x-api-key") != Some("prowlarr-key") {
                        return status(401);
                    }
                    ok(json!(w.releases.lock().unwrap().clone()))
                }
                ("POST", "/") => ok(json!({})),
                _ => status(404),
            }
        })
        .await
    }

    async fn run_with(w: &Arc<World>, global_dry: bool, job: Value, free: u64) -> (Fake, Arc<AppState>, Booster) {
        let f = serve(w.clone()).await;
        let cfgv = crate::config::merge(&json!({"enabled": true, "dry_run": false}), &job);
        let (a, _d) = app(&f.base, global_dry, json!({"jobs": {"ratio_boost": cfgv}}));
        let mut b = Booster::new(&a);
        b.free = Box::new(move |_p: &Path| Some(free));
        tick(&a, &mut b, NOW).await;
        (f, a, b)
    }

    async fn run(w: &Arc<World>) -> (Fake, Arc<AppState>, Booster) {
        run_with(w, false, json!({}), 500 * GB as u64).await
    }

    fn form(r: &Req) -> HashMap<String, String> {
        r.body
            .split('&')
            .filter_map(|kv| kv.split_once('='))
            .map(|(k, v)| (k.to_string(), unquote(v)))
            .collect()
    }

    /// Decodes `%XX` and `+` of a form value.
    fn unquote(v: &str) -> String {
        let b = v.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                b'%' if i + 2 < b.len() => {
                    out.push(u8::from_str_radix(&v[i + 1..i + 3], 16).unwrap());
                    i += 3;
                }
                b'+' => {
                    out.push(b' ');
                    i += 1;
                }
                c => {
                    out.push(c);
                    i += 1;
                }
            }
        }
        String::from_utf8(out).unwrap()
    }

    #[tokio::test]
    async fn adds_the_best_freeleech_release_once_with_category_and_tag() {
        crate::log::start_capture();
        let w = world(
            vec![qt("r1", "Movie.2024.2160p", "radarr", 1.0, 999 * HOUR, NOW - 999 * HOUR)],
            vec![rel("FileList-1", "Ok.Show.S01E01"), with(rel("FileList-2", "Best.Show.S01E02"), "leechers", json!(50))],
        );
        let (f, a, _b) = run(&w).await;
        let muts: Vec<String> = f.mutations().iter().map(|r| format!("{} {}", r.method, r.path)).collect();
        assert_eq!(muts, ["POST /api/v2/torrents/createCategory", "POST /api/v2/torrents/add", "POST /"], "{muts:?}");
        let m = f.mutations();
        let cat = form(&m[0]);
        assert_eq!((cat["category"].as_str(), cat["savePath"].as_str()), ("ratio", "D:\\Media\\Downloads\\ratio"));
        let add = form(&m[1]);
        assert!(add["urls"].ends_with("file=Best.Show.S01E02"), "{}", add["urls"]);
        assert_eq!((add["category"].as_str(), add["savepath"].as_str(), add["tags"].as_str()), ("ratio", "D:\\Media\\Downloads\\ratio", TAG));
        assert!(m[2].body.contains("Am luat la seed pentru rație: Best.Show.S01E02 (5,0 GB, 50 leecheri / 3 seederi)"), "{}", m[2].body);
        let st = a.state_file.load();
        assert_eq!(grabbed_of(st.get(STATE_KEY)).get("FileList-2"), Some(&NOW));
        assert!(f.find("GET", "/api/v1/search")[0].path.contains("indexerIds=1&type=search&limit=100"));
        assert!(f.find("DELETE", "").is_empty() && f.find("POST", "/api/v2/torrents/delete").is_empty(), "the radarr torrent is never touched");
        let logs = crate::log::captured();
        assert!(logs.iter().any(|l| l.contains("ratio boost: added 'Best.Show.S01E02'")), "{logs:?}");
        assert!(!logs.iter().any(|l| l.contains(SECRET) || l.contains("apikey")), "the download URL is never logged");
    }

    #[tokio::test]
    async fn already_grabbed_or_present_titles_are_skipped() {
        let w = world(
            vec![qt("x", "Best Show S01E02", "sonarr", 0.3, 0, NOW - HOUR)],
            vec![with(rel("FileList-2", "Best.Show.S01E02"), "leechers", json!(50)), with(rel("FileList-3", "Old.Grab"), "leechers", json!(40)), rel("FileList-1", "Ok.Show.S01E01")],
        );
        let f = serve(w.clone()).await;
        let (a, _d) = app(&f.base, false, json!({"jobs": {"ratio_boost": {"enabled": true, "dry_run": false, "indexer_id": 3}}}));
        let mut m = Map::new();
        m.insert(STATE_KEY.into(), json!({"grabbed": {"FileList-3": NOW - HOUR, "FileList-old": NOW - 8 * 86_400}}));
        a.state_file.update(m);
        let mut b = Booster::new(&a);
        b.free = Box::new(|_p: &Path| Some(500 * GB as u64));
        tick(&a, &mut b, NOW).await;
        let add = f.find("POST", "/api/v2/torrents/add");
        assert_eq!(add.len(), 1);
        assert!(form(&add[0])["urls"].ends_with("file=Ok.Show.S01E01"));
        assert!(f.find("GET", "/api/v1/indexer").is_empty(), "the configured indexer id is used");
        assert!(f.find("GET", "/api/v1/search")[0].path.contains("indexerIds=3"));
        let g = grabbed_of(a.state_file.load().get(STATE_KEY));
        assert_eq!(g.keys().cloned().collect::<std::collections::BTreeSet<_>>(), ["FileList-1".to_string(), "FileList-3".to_string()].into(), "old guids pruned");
    }

    #[tokio::test]
    async fn max_active_reached_adds_nothing() {
        let w = world(
            (0..3).map(|i| qt(&format!("h{i}"), &format!("T{i}"), "ratio", 1.0, HOUR, NOW - 2 * HOUR)).collect(),
            vec![rel("FileList-1", "A")],
        );
        let (f, _a, _b) = run(&w).await;
        assert!(f.mutations().is_empty(), "{:?}", f.mutations());
        assert!(f.find("GET", "/api/v1/").is_empty(), "Prowlarr is not even asked");
        // Two of three: one more is added.
        w.torrents.lock().unwrap().pop();
        let (f, _a, _b) = run(&w).await;
        assert_eq!(f.find("POST", "/api/v2/torrents/add").len(), 1);
    }

    /// A tick with `state` as the `ratio_boost` state object.
    async fn run_with_state(w: &Arc<World>, state: Value) -> (Fake, Arc<AppState>) {
        let f = serve(w.clone()).await;
        let (a, _d) = app(&f.base, false, json!({"jobs": {"ratio_boost": {"enabled": true, "dry_run": false}}}));
        let mut m = Map::new();
        m.insert(STATE_KEY.into(), state);
        a.state_file.update(m);
        let mut b = Booster::new(&a);
        b.free = Box::new(|_p: &Path| Some(500 * GB as u64));
        tick(&a, &mut b, NOW).await;
        (f, a)
    }

    #[tokio::test]
    async fn event_raises_the_limit_takes_unflagged_releases_and_keeps_the_event() {
        crate::log::start_capture();
        let three: Vec<Value> = (0..3).map(|i| qt(&format!("h{i}"), &format!("T{i}"), "ratio", 1.0, HOUR, NOW - 2 * HOUR)).collect();
        let w = world(three, vec![with(rel("FileList-9", "Global.Free.S01E01"), "indexerFlags", json!([]))]);
        let event = ev(true, true).to_json();
        let (f, a) = run_with_state(&w, json!({"event": event.clone()})).await;
        let add = f.find("POST", "/api/v2/torrents/add");
        assert_eq!(add.len(), 1, "3 of 7: one more is added");
        assert!(form(&add[0])["urls"].ends_with("file=Global.Free.S01E01"));
        let note = f.find("POST", "/").into_iter().find(|r| r.path == "/").unwrap();
        assert!(note.body.contains("(5,0 GB, 10 leecheri / 3 seederi, double upload, eveniment FileList)"), "{}", note.body);
        let st = a.state_file.load();
        assert_eq!(event_of(st.get(STATE_KEY)).map(|e| e.to_json()), Some(event), "the grab keeps the event");
        assert_eq!(grabbed_of(st.get(STATE_KEY)).get("FileList-9"), Some(&NOW));
        let logs = crate::log::captured();
        assert!(logs.iter().any(|l| l.contains("ratio boost: FileList event until") && l.contains("up to 7 torrents")), "{logs:?}");
        assert!(logs.iter().any(|l| l.contains("score 5.00, double upload, FileList event")), "{logs:?}");
    }

    #[tokio::test]
    async fn an_ended_event_is_cleared_and_the_normal_rules_apply() {
        let three: Vec<Value> = (0..3).map(|i| qt(&format!("h{i}"), &format!("T{i}"), "ratio", 1.0, HOUR, NOW - 2 * HOUR)).collect();
        let w = world(three, vec![rel("FileList-1", "A")]);
        let ended = Event { until: NOW, ..ev(true, true) };
        let (f, a) = run_with_state(&w, json!({"grabbed": {"FileList-0": NOW - HOUR}, "event": ended.to_json()})).await;
        assert!(f.find("POST", "/api/v2/torrents/add").is_empty(), "3 of 3 again: nothing added, nothing deleted early");
        assert!(f.find("POST", "/api/v2/torrents/delete").is_empty());
        let st = a.state_file.load();
        assert!(st[STATE_KEY].get("event").is_none(), "cleared");
        assert_eq!(grabbed_of(st.get(STATE_KEY)).len(), 1, "grabbed kept");
        // More than max_active left over from an event: kept seeding, nothing new.
        let five: Vec<Value> = (0..5).map(|i| qt(&format!("h{i}"), &format!("T{i}"), "ratio", 1.0, HOUR, NOW - 2 * HOUR)).collect();
        let w = world(five, vec![rel("FileList-1", "A")]);
        let (f, _a) = run_with_state(&w, json!({})).await;
        assert!(f.mutations().is_empty(), "{:?}", f.mutations());
        // A freeleech-less release without an event: not taken.
        let w = world(vec![], vec![with(rel("FileList-2", "Plain"), "indexerFlags", json!([]))]);
        let (f, _a) = run_with_state(&w, json!({})).await;
        assert!(f.find("POST", "/api/v2/torrents/add").is_empty());
    }

    #[tokio::test]
    async fn seeded_and_stalled_ones_go_others_stay() {
        let w = world(
            vec![
                qt("done", "Done.Show", "ratio", 1.0, 48 * HOUR, NOW - 60 * HOUR),
                qt("young", "Young.Show", "ratio", 1.0, 47 * HOUR, NOW - 60 * HOUR),
                qt("stuck", "Stuck.Show", "ratio", 0.4, 0, NOW - 25 * HOUR),
                qt("movie", "Movie", "radarr", 1.0, 999 * HOUR, NOW - 999 * HOUR),
                qt("other", "Manual", "", 0.1, 0, NOW - 999 * HOUR),
            ],
            vec![],
        );
        let (f, _a, _b) = run(&w).await;
        let dels: Vec<String> = f.find("POST", "/api/v2/torrents/delete").iter().map(|r| r.body.clone()).collect();
        assert_eq!(dels, ["hashes=done&deleteFiles=true", "hashes=stuck&deleteFiles=true"]);
        let notes: Vec<String> = f.find("POST", "/").into_iter().filter(|r| r.path == "/").map(|r| r.body).collect();
        assert!(notes[0].contains("Am terminat seed-ul pentru rație: Done.Show — ai urcat 12,0 GB"), "{notes:?}");
        assert!(notes[1].contains("Am renunțat la Stuck.Show (rație): nu s-a descărcat în 24 h"), "{notes:?}");
        // One left (young) < 3: the search ran (nothing to add).
        assert_eq!(f.find("GET", "/api/v1/search").len(), 1);
    }

    #[tokio::test]
    async fn disk_guard_skips_the_add() {
        crate::log::start_capture();
        let w = world(vec![], vec![rel("FileList-1", "Too.Big.For.Disk")]);
        let (f, _a, _b) = run_with(&w, false, json!({}), 104 * GB as u64).await;
        assert!(f.mutations().is_empty(), "{:?}", f.mutations());
        assert!(crate::log::captured().iter().any(|l| l.contains("ratio boost: 1 candidate(s) skipped: not enough free space")));
    }

    #[tokio::test]
    async fn dry_run_only_reads_and_logs() {
        crate::log::start_capture();
        let w = world(vec![qt("done", "Dry.Done", "ratio", 1.0, 50 * HOUR, NOW - 60 * HOUR)], vec![rel("FileList-1", "Dry.Candidate")]);
        for (global, job) in [(false, json!({"dry_run": true})), (true, json!({}))] {
            let (f, a, _b) = run_with(&w, global, job, 500 * GB as u64).await;
            assert!(f.mutations().is_empty(), "{:?}", f.mutations());
            assert!(a.state_file.load().get(STATE_KEY).is_none());
        }
        let logs = crate::log::captured();
        assert!(logs.iter().any(|l| l.contains("ratio boost (dry-run): would delete 'Dry.Done' with its files")), "{logs:?}");
        assert!(logs.iter().any(|l| l.contains("ratio boost (dry-run): would add 'Dry.Candidate' (5.0 GB, 10 leechers / 3 seeders")));
        assert!(!logs.iter().any(|l| l.contains(SECRET)));
    }

    #[tokio::test]
    async fn disabled_or_a_reserved_category_does_nothing() {
        let w = world(vec![qt("m", "Movie", "radarr", 1.0, 999 * HOUR, NOW - 999 * HOUR)], vec![rel("FileList-1", "A")]);
        let (f, _a, _b) = run_with(&w, false, json!({"enabled": false}), 500 * GB as u64).await;
        assert!(f.requests().is_empty());
        for cat in ["radarr", "Sonarr"] {
            let (f, _a, _b) = run_with(&w, false, json!({"category": cat}), 500 * GB as u64).await;
            assert!(f.requests().is_empty(), "{cat}");
        }
    }

    #[tokio::test]
    async fn existing_category_is_not_created_again() {
        let w = world(vec![], vec![rel("FileList-1", "A")]);
        *w.categories.lock().unwrap() = json!({"ratio": {"savePath": "D:/Media/Downloads/ratio"}});
        let (f, _a, _b) = run(&w).await;
        assert!(f.find("POST", "/api/v2/torrents/createCategory").is_empty());
        assert_eq!(f.find("POST", "/api/v2/torrents/add").len(), 1);
    }
}
