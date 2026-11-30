//! Seed keeper, every 5 minutes, first run 90 s after start: the only thing that deletes
//! torrents (plan "New behaviour" 3). qBittorrent's own share limits stay off.
//!
//! ## For `/api/status` (Phase 2a)
//! ```ignore
//! pub fn snapshot(app: &AppState) -> HashMap<String, SeedInfo>
//! pub struct SeedInfo { pub seconds: f64, pub watched: Option<bool>, pub waiting_watch: bool }
//! ```
//! Keyed by the torrent hash in lowercase (as qBittorrent reports it). `seconds` is the
//! ledger's seeded time (use it for the H&R progress instead of qBittorrent's
//! `seeding_time`), `watched` is `Some(true/false)` once the torrent is mapped to Radarr /
//! Sonarr and Plex, `None` when unknown; `waiting_watch` is "H&R done, not watched yet" (the
//! PC tab shows "gata, aștept să-l vezi"). Cheap: an in-memory copy of the last tick, read
//! from `seed-ledger.json` on first use. A torrent missing from the map has no ledger entry
//! yet (fall back to qBittorrent's numbers, `watched: null`, `waiting_watch: false`).
//!
//! ## The ledger (`seed-ledger.json` next to `state.local.json`, atomic writes)
//! Per completed FileList torrent: `seconds` seeded, `last_tick`, and the Radarr/Sonarr
//! mapping once found (`movie_id`, or `series_id` + `episode_ids`; remembered because the
//! *arr apps drop the history of a deleted item). A new entry starts at qBittorrent's
//! `seeding_time`; afterwards each tick adds the time since this process's previous tick
//! (a monotonic clock that stops while the PC sleeps; nothing on the first tick after a
//! start; at most the interval + 30 s), and only while qBittorrent answers, the torrent is
//! seeding (`uploading`, `stalledUP`, `forcedUP`) and a FileList tracker reports status 2
//! (working). The mapping also stores the item's tmdb (movie) / tvdb (series) id, checked
//! against the current item before Watched/Gone are trusted. An unreadable ledger skips
//! the tick (never overwritten).
//!
//! ## Deletion (`deleteFiles=true`: the download copy; the library hardlink stays)
//! Only for categories `radarr` / `sonarr`, content under `D:\Media\Downloads`, and only
//! when BOTH hold: H&R satisfied (ledger >= 49 h or ratio >= 1.0) AND watched-or-gone
//! (Radarr: movie file -> Plex section 1 `viewCount > 0`, or the movie is no longer in
//! Radarr; Sonarr: every episode of the download watched in Plex section 2, or the series
//! is no longer in Sonarr). Fallback for an unmapped torrent (no *arr history at all and no
//! stored mapping, e.g. the movie was deleted with its history, and the hash is not in the
//! *arr queue, which a never-imported torrent would be): once H&R is satisfied it
//! is deleted only if every file of the torrent exists under the downloads root with a
//! hard-link count of 1 (no library copy shares it). Any other unknown mapping, API error,
//! missing file, failed link query or link count > 1 keeps the torrent. Dry-run:
//! the ledger is kept (it is the app's own file), deletions are only logged.
//!
//! ## H&R deadline guard (`logic::hr_guard`)
//! After a successful tick, the completed FileList torrents of `radarr`, `sonarr` and the
//! ratio boost's category (ledger seconds, `added_on`, ratio, short title) go to
//! `app.hr_report` for the after-seed shutdown, and the ones at risk get at most one ntfy per
//! torrent per local day (`state.local.json` `hr_guard.notified`). No extra call.

use crate::app::AppState;
use crate::jobs::common::{id_of, job_str, unbiased_secs, unix_now, Quiet};
use crate::jobs::Stop;
use crate::logic::hr_guard::{self, HrEval, HrInput, HrReport};
use crate::logic::torrents::release_title;
use crate::services::arr_jobs::Arr;
use crate::services::plex_jobs::{path_key, PlexJobs};
use crate::services::qbit_jobs::QbitJobs;
use crate::{log_info, log_warning};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

pub const INTERVAL: Duration = Duration::from_secs(5 * 60);
pub const FIRST_RUN: Duration = Duration::from_secs(90);
/// The ledger file, next to `state.local.json`.
pub const LEDGER_FILE: &str = "seed-ledger.json";
/// FileList asks for 48 h; one hour of margin.
pub const HR_SECONDS: f64 = 49.0 * 3600.0;
pub const HR_RATIO: f64 = 1.0;
/// One tick never adds more than this (the interval plus some slack).
pub const MAX_TICK_SECONDS: f64 = 330.0;
/// Ledger entries of torrents gone from qBittorrent are dropped after this.
pub const PRUNE_AFTER_SECONDS: f64 = 7.0 * 86_400.0;
const SEEDING_STATES: [&str; 3] = ["uploading", "stalledUP", "forcedUP"];
const TRACKER_WORKING: i64 = 2;
const PLEX_MOVIES: u32 = 1;
const PLEX_SERIES: u32 = 2;

/// What `/api/status` shows for one seeding torrent.
#[derive(Debug, Clone, PartialEq)]
pub struct SeedInfo {
    /// Seconds seeded according to the ledger.
    pub seconds: f64,
    /// Watched in Plex (`None`: unknown mapping or not checked yet).
    pub watched: Option<bool>,
    /// H&R satisfied but not watched yet.
    pub waiting_watch: bool,
}

/// `<state dir>\seed-ledger.json`.
pub fn ledger_path(app: &AppState) -> PathBuf {
    app.state_file.path().parent().map(Path::to_path_buf).unwrap_or_default().join(LEDGER_FILE)
}

fn snapshots() -> &'static Mutex<HashMap<PathBuf, HashMap<String, SeedInfo>>> {
    static S: OnceLock<Mutex<HashMap<PathBuf, HashMap<String, SeedInfo>>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The seed info of every torrent in the ledger (see the module docs).
pub fn snapshot(app: &AppState) -> HashMap<String, SeedInfo> {
    let path = ledger_path(app);
    let mut g = snapshots().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = g.get(&path) {
        return s.clone();
    }
    match load_ledger(&path) {
        Ok(l) => {
            let s = infos_of(&l);
            g.insert(path, s.clone());
            s
        }
        Err(_) => HashMap::new(),
    }
}

fn publish(path: &Path, infos: HashMap<String, SeedInfo>) {
    snapshots().lock().unwrap_or_else(|e| e.into_inner()).insert(path.to_path_buf(), infos);
}

/// `{"torrents": {"<hash>": {...}}}`. Only a missing file is empty; an unreadable or
/// unparsable file is an error (the tick is skipped, the file is not overwritten).
pub fn load_ledger(path: &Path) -> Result<Map<String, Value>, String> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(crate::state::io_error_name(&e).to_string()),
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(m)) => match m.get("torrents") {
            Some(Value::Object(t)) => Ok(t.clone()),
            None => Ok(Map::new()),
            Some(_) => Err("TypeError".into()),
        },
        Ok(_) => Err("TypeError".into()),
        Err(_) => Err("JSONDecodeError".into()),
    }
}

/// Atomic write (`.tmp` + rename), sorted, pretty.
pub fn save_ledger(path: &Path, torrents: &Map<String, Value>) {
    let v = crate::json::sorted(&json!({"version": 1, "torrents": torrents}));
    let mut bytes = crate::json::dump_pretty(&v);
    bytes.push(b'\n');
    let tmp = crate::config::tmp_path(path);
    if let Err(e) = std::fs::write(&tmp, &bytes).and_then(|_| std::fs::rename(&tmp, path)) {
        log_warning!("seed keeper: cannot save the ledger: {}", crate::state::io_error_name(&e));
    }
}

fn infos_of(torrents: &Map<String, Value>) -> HashMap<String, SeedInfo> {
    torrents
        .iter()
        .map(|(h, e)| {
            let info = SeedInfo {
                seconds: e.get("seconds").and_then(Value::as_f64).unwrap_or(0.0),
                watched: e.get("watched").and_then(Value::as_bool),
                waiting_watch: e.get("waiting_watch").and_then(Value::as_bool).unwrap_or(false),
            };
            (h.to_ascii_lowercase(), info)
        })
        .collect()
}

// -- decisions ----------------------------------------------------------------------------

/// The ledger's new `seconds` for one tick (pure). `prev` is this process's monotonic time
/// of the previous tick for the torrent (None on the first tick after a start: credit 0).
pub fn accrue(seconds: f64, prev: Option<f64>, mono: f64, seeding: bool, tracker_working: bool) -> f64 {
    match prev {
        Some(p) if seeding && tracker_working => seconds + (mono - p).clamp(0.0, MAX_TICK_SECONDS),
        _ => seconds,
    }
}

pub fn hr_done(seconds: f64, ratio: f64) -> bool {
    seconds >= HR_SECONDS || ratio >= HR_RATIO
}

/// Watched-or-gone state of one torrent's content.
#[derive(Debug, Clone, PartialEq)]
pub enum Watch {
    Watched,
    NotWatched,
    /// The movie / series is no longer in Radarr / Sonarr.
    Gone,
    /// No Radarr/Sonarr history at all and no stored mapping (the link-count fallback).
    Unmapped,
    Unknown(String),
}

impl Watch {
    /// A stable name of the variant (the log-on-change kind).
    pub fn kind(&self) -> &'static str {
        match self {
            Watch::Watched => "watched",
            Watch::NotWatched => "unwatched",
            Watch::Gone => "gone",
            Watch::Unmapped => "unmapped",
            Watch::Unknown(_) => "unknown",
        }
    }
}

/// `path` is under `root` (`D:\Media\Downloads`), no `..` tricks.
pub fn under_root(path: &str, root: &str) -> bool {
    let (p, r) = (path_key(path), path_key(root));
    !p.is_empty() && !r.is_empty() && p.starts_with(&format!("{r}\\")) && !p.split('\\').any(|c| c == "..")
}

/// Hard-link count of a file (a trait so tests can fake it).
pub trait LinkCounter: Send + Sync {
    fn links(&self, path: &Path) -> Result<u32, String>;
}

/// `GetFileInformationByHandle(...).nNumberOfLinks`.
pub struct Win32Links;

impl LinkCounter for Win32Links {
    #[cfg(windows)]
    fn links(&self, path: &Path) -> Result<u32, String> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};
        let f = std::fs::File::open(path).map_err(|e| crate::state::io_error_name(&e).to_string())?;
        // SAFETY: a valid open handle and a zeroed out struct for the call to fill.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetFileInformationByHandle(f.as_raw_handle(), &mut info) };
        if ok == 0 {
            return Err("GetFileInformationByHandle failed".into());
        }
        Ok(info.nNumberOfLinks)
    }

    #[cfg(not(windows))]
    fn links(&self, path: &Path) -> Result<u32, String> {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).map(|m| m.nlink() as u32).map_err(|e| e.to_string())
    }
}

/// The fallback check: every file of the torrent (`save_path` + qBittorrent's relative
/// names) is under `root` and `content_path` and has exactly one link. `Err` says why not.
pub fn no_library_copy(save_path: &str, content_path: &str, root: &str, names: &[String], links: &dyn LinkCounter) -> Result<(), String> {
    if names.is_empty() {
        return Err("qBittorrent lists no files".into());
    }
    let content = path_key(content_path);
    for n in names {
        let full = format!("{}\\{}", save_path.trim_end_matches(['\\', '/']), n.replace('/', "\\"));
        let key = path_key(&full);
        if !under_root(&full, root) || !(key == content || key.starts_with(&format!("{content}\\"))) {
            return Err(format!("file outside the torrent folder: {n}"));
        }
        match links.links(Path::new(&full)) {
            Ok(1) => {}
            Ok(c) => return Err(format!("{n} has {c} links (library copy)")),
            Err(e) => return Err(format!("{n}: {e}")),
        }
    }
    Ok(())
}

/// Per-tick cache of the upstream lists (each fetched at most once per tick).
#[derive(Default)]
struct Ctx {
    movies: Option<Result<HashMap<i64, Value>, String>>,
    series: Option<Result<HashMap<i64, Value>, String>>,
    /// Keyed by "is Radarr".
    queue: HashMap<bool, Result<HashSet<String>, String>>,
    views: HashMap<u32, Result<HashMap<String, i64>, String>>,
    episodes: HashMap<i64, Result<SeriesEpisodes, String>>,
}

/// Sonarr episodes by id and episode file paths by id, of one series.
type SeriesEpisodes = (HashMap<i64, Value>, HashMap<i64, String>);

pub struct Keeper {
    pub qbit: QbitJobs,
    pub links: Box<dyn LinkCounter>,
    filelist: Regex,
    last: HashMap<String, String>,
    quiet: Quiet,
    /// Monotonic time of the previous tick per torrent (this process only).
    mono: HashMap<String, f64>,
}

impl Keeper {
    pub fn new(app: &AppState) -> Keeper {
        let pat = app
            .config
            .get("filelist_tracker_regex")
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_else(|| crate::config::DEFAULT_FILELIST_REGEX.into());
        let filelist = Regex::new(&format!("(?i){pat}"))
            .unwrap_or_else(|_| Regex::new(&format!("(?i){}", crate::config::DEFAULT_FILELIST_REGEX)).expect("regex"));
        Keeper { qbit: QbitJobs::new(app.services.qbittorrent.c.clone()), links: Box::new(Win32Links), filelist, last: HashMap::new(), quiet: Quiet::default(), mono: HashMap::new() }
    }

    /// Log a keep/delete reason when its kind changes for this torrent.
    fn note(&mut self, hash: &str, kind: &str, line: String) {
        if self.last.get(hash).map(String::as_str) != Some(kind) {
            log_info!("{line}");
            self.last.insert(hash.to_string(), kind.to_string());
        }
    }
}

/// Start the loop.
pub fn spawn(app: Arc<AppState>, mut stop: Stop) {
    tokio::spawn(async move {
        if stop.sleep(FIRST_RUN).await {
            return;
        }
        let mut k = Keeper::new(&app);
        loop {
            tick(&app, &mut k, unix_now(), unbiased_secs()).await;
            if stop.sleep(INTERVAL).await {
                return;
            }
        }
    });
}

fn s<'a>(t: &'a Value, k: &str) -> &'a str {
    t.get(k).and_then(Value::as_str).unwrap_or("")
}

fn f(t: &Value, k: &str) -> f64 {
    t.get(k).and_then(Value::as_f64).unwrap_or(0.0)
}

/// One run. `now` is unix seconds (pruning, `last_tick`), `mono` the monotonic clock in
/// seconds (accrual).
pub async fn tick(app: &AppState, k: &mut Keeper, now: f64, mono: f64) {
    let path = ledger_path(app);
    let mut ledger = match load_ledger(&path) {
        Ok(l) => {
            k.quiet.clear("ledger");
            l
        }
        Err(t) => {
            k.quiet.warn("ledger", format!("seed keeper: the ledger is unreadable ({t}), tick skipped"));
            return;
        }
    };
    let torrents = match k.qbit.torrents().await {
        Ok(t) => {
            if k.quiet.clear("qbit") {
                log_info!("seed keeper: qBittorrent reachable again");
            }
            t
        }
        Err(e) => {
            k.quiet.warn("qbit", format!("seed keeper: qBittorrent failed, nothing accrued: {e}"));
            return;
        }
    };
    let root = job_str(app, "seed_keeper", "downloads_root", "D:\\Media\\Downloads");
    // The H&R guard looks at radarr, sonarr and the ratio boost's category.
    let hr_on = hr_guard::settings(app).enabled;
    let ratio_cat = crate::jobs::ratio_boost::settings(app).category.to_ascii_lowercase();
    let mut hr_inputs = Vec::new();
    let mut ctx = Ctx::default();
    let mut present = HashSet::new();
    for t in &torrents {
        let hash = s(t, "hash").trim().to_ascii_lowercase();
        if hash.is_empty() || f(t, "progress") < 1.0 {
            continue;
        }
        present.insert(hash.clone());
        let name = s(t, "name").to_string();
        let trackers = k.qbit.trackers(&hash, &k.filelist).await;
        let (is_fl, fl_working) = match &trackers {
            Ok(ts) => (ts.iter().any(|x| x.filelist), ts.iter().any(|x| x.filelist && x.status == TRACKER_WORKING)),
            Err(_) => (ledger.contains_key(&hash), false),
        };
        if !is_fl {
            continue; // not a FileList torrent: no H&R ledger, never deleted here
        }
        let mut entry = match ledger.get(&hash) {
            Some(Value::Object(e)) => e.clone(),
            _ => {
                let mut e = Map::new();
                e.insert("seconds".into(), json!(f(t, "seeding_time").max(0.0)));
                e.insert("last_tick".into(), json!(now));
                ledger.insert(hash.clone(), Value::Object(e.clone()));
                e
            }
        };
        let seeding = SEEDING_STATES.contains(&s(t, "state"));
        let secs = accrue(
            entry.get("seconds").and_then(Value::as_f64).unwrap_or(0.0),
            k.mono.insert(hash.clone(), mono),
            mono,
            seeding,
            fl_working && trackers.is_ok(),
        );
        entry.insert("seconds".into(), json!(secs));
        entry.insert("last_tick".into(), json!(now));

        let cat = s(t, "category").to_ascii_lowercase();
        let ratio = f(t, "ratio");
        let done = hr_done(secs, ratio);
        let hours = format!("{:.1}", secs / 3600.0);
        let mut watched = None;
        let mut waiting = false;
        if cat != "radarr" && cat != "sonarr" {
            k.note(&hash, "category", format!("seed keeper: keeping '{name}': category '{cat}' is not radarr/sonarr"));
        } else if !under_root(s(t, "content_path"), &root) || !under_root(s(t, "save_path"), &root) {
            k.note(&hash, "path", format!("seed keeper: keeping '{name}': content is not under {root}"));
        } else {
            let w = watch_state(app, &cat, &hash, &mut entry, &mut ctx).await;
            watched = match w {
                Watch::Watched => Some(true),
                Watch::NotWatched => Some(false),
                _ => None,
            };
            waiting = done && w == Watch::NotWatched;
            let why = match &w {
                Watch::Watched => "watched".to_string(),
                Watch::Gone => format!("no longer in {}", if cat == "radarr" { "Radarr" } else { "Sonarr" }),
                Watch::NotWatched => "not watched yet".to_string(),
                Watch::Unmapped => "not in Radarr/Sonarr history".to_string(),
                Watch::Unknown(r) => format!("unknown ({r})"),
            };
            // A tracker query error is an API error too: keep.
            let mut delete = done && trackers.is_ok() && matches!(w, Watch::Watched | Watch::Gone);
            let mut why = why;
            if done && trackers.is_ok() && w == Watch::Unmapped {
                let check = match k.qbit.files(&hash).await {
                    Ok(names) => no_library_copy(s(t, "save_path"), s(t, "content_path"), &root, &names, &*k.links),
                    Err(e) => Err(format!("qBittorrent files: {e}")),
                };
                match check {
                    Ok(()) => {
                        delete = true;
                        why = "no library copy (link count 1)".into();
                    }
                    Err(r) => why = format!("{why}, kept: {r}"),
                }
            }
            let detail = format!("seeded {hours} h, ratio {ratio:.2}, {why}");
            if !delete {
                let kind = format!("{}|{}", if done { "hr" } else { "pending" }, w.kind());
                let hr = if done { "H&R done" } else { "H&R pending" };
                k.note(&hash, &kind, format!("seed keeper: keeping '{name}': {hr} ({detail})"));
            } else if app.dry_run {
                k.note(&hash, "dry-delete", format!("dry-run: would delete torrent '{name}' with its download copy ({detail})"));
            } else {
                match k.qbit.delete_with_files(&hash).await {
                    Ok(()) => {
                        log_info!("seed keeper: deleted torrent '{name}' with its download copy ({detail})");
                        ledger.remove(&hash);
                        k.last.remove(&hash);
                        continue;
                    }
                    Err(e) => k.note(&hash, "delete-failed", format!("seed keeper: deleting '{name}' failed, kept: {e}")),
                }
            }
        }
        entry.insert("watched".into(), watched.map(Value::Bool).unwrap_or(Value::Null));
        entry.insert("waiting_watch".into(), Value::Bool(waiting));
        if hr_on && (cat == "radarr" || cat == "sonarr" || (!ratio_cat.is_empty() && cat == ratio_cat)) {
            if let Some(added_on) = t.get("added_on").and_then(Value::as_i64).filter(|a| *a > 0) {
                hr_inputs.push(HrInput { hash: hash.clone(), title: release_title(Some(&name)), added_on, seeded: secs, ratio });
            }
        }
        ledger.insert(hash, Value::Object(entry));
    }
    // Torrents removed from qBittorrent by hand age out of the ledger.
    ledger.retain(|h, e| present.contains(h) || now - e.get("last_tick").and_then(Value::as_f64).unwrap_or(0.0) < PRUNE_AFTER_SECONDS);
    save_ledger(&path, &ledger);
    publish(&path, infos_of(&ledger));
    if hr_on {
        hr_guard_tick(app, k, HrReport { at: now, inputs: hr_inputs }).await;
    }
}

/// The H&R guard after a successful tick (`logic::hr_guard`): keep the inputs for the
/// after-seed shutdown, then at most one ntfy per torrent per local day for the ones at risk.
/// No call of its own besides that ntfy; a state file it cannot read sends nothing.
async fn hr_guard_tick(app: &AppState, k: &mut Keeper, report: HrReport) {
    let s = hr_guard::settings(app);
    *app.hr_report.lock().unwrap_or_else(|e| e.into_inner()) = Some(report.clone());
    crate::logic::after_seed::on_keeper_report(app, &report, &s);
    if !app.notifier.enabled() {
        return;
    }
    let tz = hr_guard::SystemTz;
    let now = report.at as i64;
    let evals: Vec<HrEval> = report.inputs.iter().map(|i| hr_guard::evaluate(i, now, &s, &tz, false)).collect();
    if !evals.iter().any(|e| e.at_risk) {
        return;
    }
    let state = match app.state_file.try_load() {
        Ok(st) => {
            k.quiet.clear("hr-state");
            st
        }
        Err(t) => {
            k.quiet.warn("hr-state", format!("H&R guard: the state file is unreadable ({t}), no notification"));
            return;
        }
    };
    let notified = state.get("hr_guard").and_then(|v| v.get("notified")).and_then(Value::as_object).cloned().unwrap_or_default();
    let Some((msg, marks)) = hr_guard::notify_plan(&evals, &notified, now, &tz) else { return };
    let fresh = marks.len();
    log_info!("H&R guard: {fresh} torrent(s) may miss the FileList 48 h, notifying");
    if app.notifier.send("Seed FileList", &msg, None, None, crate::services::ntfy::TIMEOUT).await {
        let mut changes = Map::new();
        changes.insert("hr_guard".into(), json!({"notified": marks}));
        app.state_file.update(changes);
    }
}


/// Radarr movies or Sonarr series by id, fetched once per tick. An empty library is
/// suspicious (fresh database, wrong instance): an error, never "gone".
async fn items(app: &AppState, ctx: &mut Ctx, radarr: bool) -> Result<HashMap<i64, Value>, String> {
    let slot = if radarr { &ctx.movies } else { &ctx.series };
    if let Some(r) = slot {
        return r.clone();
    }
    let arr = if radarr { Arr::radarr(app.services.radarr.c.clone()) } else { app.services.sonarr.arr() };
    let r = arr.items().await.map_err(|e| format!("{} items: {e}", arr.label()));
    let r = r.and_then(|l| if l.is_empty() { Err(format!("{} returned an empty library", arr.label())) } else { Ok(l) });
    let r: Result<HashMap<i64, Value>, String> = r.map(|l| l.into_iter().filter_map(|m| Some((id_of(m.get("id"))?, m))).collect());
    if radarr {
        ctx.movies = Some(r.clone());
    } else {
        ctx.series = Some(r.clone());
    }
    r
}

/// The upper-case download ids in the Radarr/Sonarr queue (all pages), once per tick.
async fn queue_ids(app: &AppState, ctx: &mut Ctx, radarr: bool) -> Result<HashSet<String>, String> {
    if let Some(r) = ctx.queue.get(&radarr) {
        return r.clone();
    }
    let arr = if radarr { Arr::radarr(app.services.radarr.c.clone()) } else { app.services.sonarr.arr() };
    let r = arr
        .queue_all()
        .await
        .map(|q| q.iter().filter_map(|x| x.get("downloadId").and_then(Value::as_str)).map(|d| d.trim().to_ascii_uppercase()).collect())
        .map_err(|e| format!("{} queue: {e}", arr.label()));
    ctx.queue.insert(radarr, r.clone());
    r
}

async fn views(app: &AppState, ctx: &mut Ctx, section: u32) -> Result<HashMap<String, i64>, String> {
    if let Some(v) = ctx.views.get(&section) {
        return v.clone();
    }
    let r = PlexJobs::new(app.services.plex.c.clone())
        .view_counts(section, section == PLEX_SERIES)
        .await
        .map_err(|e| format!("Plex section {section}: {e}"));
    ctx.views.insert(section, r.clone());
    r
}

/// The external id that identifies an item across *arr ids: tmdb (movies), tvdb (series).
fn ext_field(radarr: bool) -> (&'static str, &'static str) {
    if radarr {
        ("tmdbId", "tmdb_id")
    } else {
        ("tvdbId", "tvdb_id")
    }
}

/// Resolve (and remember) the mapping, then decide watched / gone / unknown.
async fn watch_state(app: &AppState, cat: &str, hash: &str, entry: &mut Map<String, Value>, ctx: &mut Ctx) -> Watch {
    let radarr = cat == "radarr";
    let arr = if radarr { Arr::radarr(app.services.radarr.c.clone()) } else { app.services.sonarr.arr() };
    let id_key = if radarr { "movie_id" } else { "series_id" };
    let (ext_api, ext_key) = ext_field(radarr);
    if id_of(entry.get(id_key)).is_none() {
        let recs = match arr.history_for_download(hash).await {
            Ok(r) => r,
            Err(e) => return Watch::Unknown(format!("{} history: {e}", arr.label())),
        };
        if recs.is_empty() {
            // Never imported: a torrent still in the queue (or added by hand and tracked as
            // an unknown queue item) is not "unmapped".
            return match queue_ids(app, ctx, radarr).await {
                Ok(q) if q.contains(&hash.to_ascii_uppercase()) => Watch::Unknown(format!("in the {} queue", arr.label())),
                Ok(_) => Watch::Unmapped,
                Err(e) => Watch::Unknown(e),
            };
        }
        let field = if radarr { "movieId" } else { "seriesId" };
        let ids: HashSet<i64> = recs.iter().filter_map(|r| id_of(r.get(field))).collect();
        if ids.len() != 1 {
            return Watch::Unknown(format!("{} history has {} item(s) for it", arr.label(), ids.len()));
        }
        let id = *ids.iter().next().unwrap_or(&0);
        let lib = match items(app, ctx, radarr).await {
            Ok(m) => m,
            Err(e) => return Watch::Unknown(e),
        };
        let Some(ext) = lib.get(&id).and_then(|m| id_of(m.get(ext_api))) else {
            return Watch::Unknown(format!("{} item {id} from the history is not in the library", arr.label()));
        };
        let mut eps: Vec<i64> = recs.iter().filter_map(|r| id_of(r.get("episodeId"))).collect::<HashSet<_>>().into_iter().collect();
        eps.sort_unstable();
        if !radarr && eps.is_empty() {
            return Watch::Unknown("Sonarr history has no episodes for it".into());
        }
        entry.insert("arr".into(), json!(cat));
        entry.insert(id_key.into(), json!(id));
        entry.insert(ext_key.into(), json!(ext));
        if !radarr {
            entry.insert("episode_ids".into(), json!(eps));
        }
    }
    let id = id_of(entry.get(id_key)).unwrap_or(0);
    let lib = match items(app, ctx, radarr).await {
        Ok(m) => m,
        Err(e) => return Watch::Unknown(e),
    };
    let stored_ext = id_of(entry.get(ext_key));
    let item = match (lib.get(&id), stored_ext) {
        (Some(it), Some(ext)) if id_of(it.get(ext_api)) == Some(ext) => it,
        (Some(_), Some(_)) => return Watch::Unknown(format!("{} id {id} now belongs to another title", arr.label())),
        (Some(it), None) => match id_of(it.get(ext_api)) {
            // A mapping stored before the external id was recorded: record it now.
            Some(ext) => {
                entry.insert(ext_key.into(), json!(ext));
                it
            }
            None => return Watch::Unknown(format!("{} item {id} has no {ext_api}", arr.label())),
        },
        (None, Some(ext)) => {
            // Gone only if the title is not back under a new id.
            return if lib.values().any(|m| id_of(m.get(ext_api)) == Some(ext)) {
                Watch::Unknown(format!("re-added to {} under a new id", arr.label()))
            } else {
                Watch::Gone
            };
        }
        (None, None) => return Watch::Unknown(format!("{} item {id} is gone but its {ext_api} was never recorded", arr.label())),
    };
    if radarr {
        let Some(file) = item.get("movieFile").and_then(|f| f.get("path")).and_then(Value::as_str) else {
            return Watch::Unknown("the movie has no file".into());
        };
        let v = match views(app, ctx, PLEX_MOVIES).await {
            Ok(v) => v,
            Err(e) => return Watch::Unknown(e),
        };
        return match v.get(&path_key(file)) {
            Some(n) if *n > 0 => Watch::Watched,
            Some(_) => Watch::NotWatched,
            None => Watch::Unknown("not in Plex".into()),
        };
    }
    let cached = ctx.episodes.get(&id).cloned();
    let r = match cached {
        Some(r) => r,
        None => {
            let (e, fl) = (arr.episodes(id).await, arr.episode_files(id).await);
            let r: Result<SeriesEpisodes, String> = match (e, fl) {
                (Ok(e), Ok(fl)) => Ok((
                    e.into_iter().filter_map(|x| Some((id_of(x.get("id"))?, x))).collect(),
                    fl.iter().filter_map(|x| Some((id_of(x.get("id"))?, x.get("path")?.as_str()?.to_string()))).collect(),
                )),
                (Err(e), _) | (_, Err(e)) => Err(format!("Sonarr episodes: {e}")),
            };
            ctx.episodes.insert(id, r.clone());
            r
        }
    };
    let (eps, files) = match r {
        Ok(x) => x,
        Err(e) => return Watch::Unknown(e),
    };
    let v = match views(app, ctx, PLEX_SERIES).await {
        Ok(v) => v,
        Err(e) => return Watch::Unknown(e),
    };
    let wanted: Vec<i64> = entry.get("episode_ids").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_i64).collect()).unwrap_or_default();
    if wanted.is_empty() {
        return Watch::Unknown("no episodes".into());
    }
    let mut any_unwatched = false;
    for e in wanted {
        let Some(ep) = eps.get(&e) else { return Watch::Unknown(format!("episode {e} not in Sonarr")) };
        let Some(path) = id_of(ep.get("episodeFileId")).and_then(|fid| files.get(&fid)) else {
            return Watch::Unknown(format!("episode {e} has no file"));
        };
        match v.get(&path_key(path)) {
            Some(n) if *n > 0 => {}
            Some(_) => any_unwatched = true,
            None => return Watch::Unknown(format!("episode {e} not in Plex")),
        }
    }
    if any_unwatched {
        Watch::NotWatched
    } else {
        Watch::Watched
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::testutil::{app, fake, ok, status, Fake, Req, Resp};

    const H: &str = "abcdef0123456789abcdef0123456789abcdef01";

    struct World {
        torrent: Mutex<Value>,
        tracker_status: Mutex<i64>,
        radarr_history: Mutex<Resp>,
        movies: Mutex<Resp>,
        queue: Mutex<Resp>,
        plex_movie_views: Mutex<i64>,
        sonarr_series: Value,
        sonarr_eps_watched: Vec<i64>,
    }

    fn torrent(cat: &str, state: &str, seeding_time: i64, ratio: f64) -> Value {
        json!({"hash": H, "name": "Dune.2021.2160p", "category": cat, "state": state, "progress": 1.0,
               "ratio": ratio, "seeding_time": seeding_time,
               "content_path": "D:\\Media\\Downloads\\radarr\\Dune.2021.2160p", "save_path": "D:\\Media\\Downloads\\radarr"})
    }

    fn hist(recs: Value) -> Resp {
        let n = recs.as_array().map(Vec::len).unwrap_or(0);
        ok(json!({"page": 1, "pageSize": 200, "totalRecords": n, "records": recs}))
    }

    fn dune_history() -> Resp {
        hist(json!([{"movieId": 10, "downloadId": H.to_uppercase()}]))
    }

    fn movies() -> Value {
        json!([{"id": 10, "title": "Dune", "tmdbId": 438631, "movieFile": {"path": "D:\\Media\\Movies\\Dune (2021)\\Dune.mkv"}},
               {"id": 11, "tmdbId": 1}])
    }

    fn world() -> World {
        World {
            torrent: Mutex::new(torrent("radarr", "stalledUP", 1000, 0.1)),
            tracker_status: Mutex::new(2),
            radarr_history: Mutex::new(dune_history()),
            movies: Mutex::new(ok(movies())),
            queue: Mutex::new(hist(json!([{"downloadId": "OTHER"}]))),
            plex_movie_views: Mutex::new(0),
            sonarr_series: json!([{"id": 4, "title": "Show", "tvdbId": 77}]),
            sonarr_eps_watched: vec![],
        }
    }

    async fn serve(w: Arc<World>) -> Fake {
        fake(move |r: &Req| {
            let p = r.path.as_str();
            let sonarr = r.header("x-api-key") == Some("sonarr-key");
            if p == "/api/v2/torrents/info" {
                return ok(json!([w.torrent.lock().unwrap().clone()]));
            }
            if p.starts_with("/api/v2/torrents/trackers") {
                let st = *w.tracker_status.lock().unwrap();
                return ok(json!([{"url": "** [DHT] **", "status": 0}, {"url": "https://reactor.filelist.io/x/announce", "status": st}]));
            }
            if p.starts_with("/api/v2/torrents/files") {
                return ok(json!([{"name": "Dune.2021.2160p/Dune.mkv", "size": 1}, {"name": "Dune.2021.2160p/Sample/s.mkv", "size": 1}]));
            }
            if p.starts_with("/api/v2/torrents/delete") {
                return ok(json!({}));
            }
            if p.starts_with("/api/v3/history") {
                if sonarr {
                    let dl = H.to_uppercase();
                    return hist(json!([{"seriesId": 4, "episodeId": 41, "downloadId": dl}, {"seriesId": 4, "episodeId": 42, "downloadId": dl}]));
                }
                return w.radarr_history.lock().unwrap().clone();
            }
            if p.starts_with("/api/v3/queue") {
                return w.queue.lock().unwrap().clone();
            }
            if p == "/api/v3/movie" {
                return w.movies.lock().unwrap().clone();
            }
            if p == "/api/v3/series" {
                return ok(w.sonarr_series.clone());
            }
            if p.starts_with("/api/v3/episodefile") {
                return ok(json!([{"id": 141, "path": "D:\\Media\\Seriale\\Show\\S01\\e1.mkv"}, {"id": 142, "path": "D:\\Media\\Seriale\\Show\\S01\\e2.mkv"}]));
            }
            if p.starts_with("/api/v3/episode?") {
                return ok(json!([{"id": 41, "episodeFileId": 141}, {"id": 42, "episodeFileId": 142}]));
            }
            if p.starts_with("/library/sections/1/all") {
                let v = *w.plex_movie_views.lock().unwrap();
                return ok(json!({"MediaContainer": {"Metadata": [{"viewCount": v, "Media": [{"Part": [{"file": "D:\\Media\\Movies\\Dune (2021)\\Dune.mkv"}]}]}]}}));
            }
            if p.starts_with("/library/sections/2/all") {
                let md: Vec<Value> = [1, 2].iter().map(|n| json!({"viewCount": i64::from(w.sonarr_eps_watched.contains(n)), "Media": [{"Part": [{"file": format!("D:\\Media\\Seriale\\Show\\S01\\e{n}.mkv")}]}]})).collect();
                return ok(json!({"MediaContainer": {"Metadata": md}}));
            }
            status(404)
        })
        .await
    }

    async fn setup(w: World, dry: bool) -> (Fake, Arc<AppState>, Arc<World>, Keeper) {
        let w = Arc::new(w);
        let f = serve(w.clone()).await;
        let (a, _d) = app(&f.base, dry, json!({}));
        let k = Keeper::new(&a);
        (f, a, w, k)
    }

    /// One tick with the same wall and monotonic time.
    async fn at(a: &AppState, k: &mut Keeper, t: f64) {
        tick(a, k, t, t).await;
    }

    fn entry(a: &AppState) -> Value {
        load_ledger(&ledger_path(a)).unwrap().get(H).cloned().unwrap_or(Value::Null)
    }

    fn set_entry(a: &AppState, e: Value) {
        let mut m = Map::new();
        m.insert(H.into(), e);
        save_ledger(&ledger_path(a), &m);
    }

    /// An entry already mapped to Dune (movie 10, tmdb 438631) with `secs` seeded.
    fn dune_entry(secs: f64) -> Value {
        json!({"seconds": secs, "last_tick": 0.0, "arr": "radarr", "movie_id": 10, "tmdb_id": 438631})
    }

    fn deletes(f: &Fake) -> Vec<Req> {
        f.find("POST", "/api/v2/torrents/delete")
    }

    #[tokio::test]
    async fn new_entry_starts_at_qbittorrent_seeding_time_then_accrues_capped() {
        let (_f, a, _w, mut k) = setup(world(), false).await;
        at(&a, &mut k, 10_000.0).await;
        assert_eq!(entry(&a)["seconds"], json!(1000.0));
        // 1 hour later (monotonic): only interval + 30 s are added.
        at(&a, &mut k, 13_600.0).await;
        assert_eq!(entry(&a)["seconds"], json!(1330.0));
        // 5 minutes later: 5 minutes.
        at(&a, &mut k, 13_900.0).await;
        assert_eq!(entry(&a)["seconds"], json!(1630.0));
        assert_eq!(entry(&a)["movie_id"], json!(10));
        assert_eq!(entry(&a)["tmdb_id"], json!(438631));
        let snap = snapshot(&a);
        assert_eq!(snap[H], SeedInfo { seconds: 1630.0, watched: Some(false), waiting_watch: false });
    }

    #[tokio::test]
    async fn wall_clock_jumps_do_not_count_only_the_monotonic_clock() {
        let (_f, a, _w, mut k) = setup(world(), false).await;
        tick(&a, &mut k, 1000.0, 50.0).await;
        // The PC slept 8 hours: wall time jumped, the unbiased clock moved 300 s.
        tick(&a, &mut k, 1000.0 + 8.0 * 3600.0, 350.0).await;
        assert_eq!(entry(&a)["seconds"], json!(1300.0));
    }

    #[tokio::test]
    async fn first_tick_after_a_restart_credits_nothing() {
        let (_f, a, _w, mut k) = setup(world(), false).await;
        set_entry(&a, dune_entry(5000.0));
        at(&a, &mut k, 9_999_999.0).await;
        assert_eq!(entry(&a)["seconds"], json!(5000.0));
        at(&a, &mut k, 9_999_999.0 + 120.0).await;
        assert_eq!(entry(&a)["seconds"], json!(5120.0));
    }

    #[tokio::test]
    async fn no_accrual_without_a_working_tracker_or_while_stopped() {
        let (_f, a, w, mut k) = setup(world(), false).await;
        at(&a, &mut k, 0.0).await;
        *w.tracker_status.lock().unwrap() = 4;
        at(&a, &mut k, 300.0).await;
        assert_eq!(entry(&a)["seconds"], json!(1000.0));
        *w.tracker_status.lock().unwrap() = 2;
        *w.torrent.lock().unwrap() = torrent("radarr", "stoppedUP", 1000, 0.1);
        at(&a, &mut k, 600.0).await;
        assert_eq!(entry(&a)["seconds"], json!(1000.0));
        *w.torrent.lock().unwrap() = torrent("radarr", "uploading", 1000, 0.1);
        at(&a, &mut k, 900.0).await;
        assert_eq!(entry(&a)["seconds"], json!(1300.0));
    }

    #[tokio::test]
    async fn qbittorrent_down_accrues_nothing() {
        let f = fake(|_r: &Req| status(500)).await;
        let (a, _d) = app(&f.base, false, json!({}));
        let mut k = Keeper::new(&a);
        set_entry(&a, json!({"seconds": 5.0, "last_tick": 0.0}));
        at(&a, &mut k, 300.0).await;
        assert_eq!(entry(&a)["seconds"], json!(5.0));
    }

    #[tokio::test]
    async fn unreadable_ledger_skips_the_tick_and_is_not_overwritten() {
        let (f, a, w, mut k) = setup(world(), false).await;
        *w.plex_movie_views.lock().unwrap() = 1;
        *w.torrent.lock().unwrap() = torrent("radarr", "stalledUP", 999_999, 5.0);
        std::fs::write(ledger_path(&a), "{\"torrents\": {broken").unwrap();
        at(&a, &mut k, 0.0).await;
        assert!(f.requests().is_empty(), "nothing asked, nothing deleted");
        assert_eq!(std::fs::read_to_string(ledger_path(&a)).unwrap(), "{\"torrents\": {broken");
        assert!(load_ledger(&ledger_path(&a)).is_err());
        std::fs::remove_file(ledger_path(&a)).unwrap();
        assert_eq!(load_ledger(&ledger_path(&a)), Ok(Map::new()));
    }

    #[tokio::test]
    async fn hr_and_watched_deletes_with_files() {
        let (f, a, w, mut k) = setup(world(), false).await;
        *w.plex_movie_views.lock().unwrap() = 1;
        set_entry(&a, json!({"seconds": HR_SECONDS, "last_tick": 0.0}));
        at(&a, &mut k, 300.0).await;
        let d = deletes(&f);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].body, format!("hashes={H}&deleteFiles=true"));
        assert_eq!(entry(&a), Value::Null);
        // The history lookup used the upper-case hash.
        assert!(f.find("GET", "/api/v3/history").iter().all(|r| r.path.contains(&H.to_uppercase())));
    }

    #[tokio::test]
    async fn ratio_one_counts_as_hr() {
        let (f, a, w, mut k) = setup(world(), false).await;
        *w.plex_movie_views.lock().unwrap() = 3;
        *w.torrent.lock().unwrap() = torrent("radarr", "stalledUP", 10, 1.0);
        at(&a, &mut k, 0.0).await;
        assert_eq!(deletes(&f).len(), 1);
    }

    #[tokio::test]
    async fn hr_but_unwatched_keeps_and_waits() {
        let (f, a, _w, mut k) = setup(world(), false).await;
        set_entry(&a, json!({"seconds": HR_SECONDS + 1.0, "last_tick": 0.0}));
        at(&a, &mut k, 300.0).await;
        assert!(deletes(&f).is_empty());
        let s = snapshot(&a);
        assert_eq!(s[H].watched, Some(false));
        assert!(s[H].waiting_watch);
    }

    #[tokio::test]
    async fn watched_but_hr_pending_keeps() {
        let (f, a, w, mut k) = setup(world(), false).await;
        *w.plex_movie_views.lock().unwrap() = 1;
        at(&a, &mut k, 0.0).await;
        assert!(deletes(&f).is_empty());
        assert_eq!(snapshot(&a)[H], SeedInfo { seconds: 1000.0, watched: Some(true), waiting_watch: false });
    }

    #[tokio::test]
    async fn removed_from_radarr_deletes_using_the_remembered_mapping() {
        let (f, a, w, mut k) = setup(world(), false).await;
        at(&a, &mut k, 0.0).await; // mapping remembered: movie 10, tmdb 438631
        // Radarr deleted the movie and its history.
        *w.radarr_history.lock().unwrap() = hist(json!([]));
        *w.movies.lock().unwrap() = ok(json!([{"id": 11, "tmdbId": 1}]));
        let mut e = entry(&a);
        e["seconds"] = json!(HR_SECONDS);
        set_entry(&a, e);
        at(&a, &mut k, 300.0).await;
        assert_eq!(deletes(&f).len(), 1);
    }

    #[tokio::test]
    async fn reused_id_or_readded_title_is_not_trusted() {
        // Movie id 10 now belongs to another title (different tmdb): neither watched nor gone.
        let (f, a, w, mut k) = setup(world(), false).await;
        *w.plex_movie_views.lock().unwrap() = 1;
        *w.movies.lock().unwrap() = ok(json!([{"id": 10, "tmdbId": 999, "movieFile": {"path": "D:\\Media\\Movies\\Dune (2021)\\Dune.mkv"}}]));
        set_entry(&a, dune_entry(HR_SECONDS + 1.0));
        at(&a, &mut k, 0.0).await;
        assert!(deletes(&f).is_empty());
        assert_eq!(snapshot(&a)[H].watched, None);
        // Dune deleted and re-added under id 12: not "gone".
        let (f, a, w, mut k) = setup(world(), false).await;
        *w.movies.lock().unwrap() = ok(json!([{"id": 12, "tmdbId": 438631}]));
        set_entry(&a, dune_entry(HR_SECONDS + 1.0));
        at(&a, &mut k, 0.0).await;
        assert!(deletes(&f).is_empty());
    }

    #[tokio::test]
    async fn api_errors_and_unknown_mappings_keep() {
        for case in 0..5 {
            let (f, a, w, mut k) = setup(world(), false).await;
            *w.plex_movie_views.lock().unwrap() = 1;
            match case {
                0 => *w.radarr_history.lock().unwrap() = status(500),
                1 => *w.radarr_history.lock().unwrap() = ok(json!({"records": []})), // no totalRecords
                2 => *w.movies.lock().unwrap() = status(503),
                3 => *w.movies.lock().unwrap() = ok(json!([])), // empty library is never "gone"
                _ => *w.movies.lock().unwrap() = ok(json!([{"id": 11, "tmdbId": 1}])), // history item not in Radarr
            }
            set_entry(&a, json!({"seconds": HR_SECONDS + 1.0, "last_tick": 0.0}));
            at(&a, &mut k, 300.0).await;
            assert!(deletes(&f).is_empty(), "case {case}");
            assert_eq!(snapshot(&a)[H].watched, None, "case {case}");
        }
    }

    #[tokio::test]
    async fn history_is_filtered_by_download_id_and_paged() {
        // The server ignores the filter and pages: only our record counts.
        let pages = Arc::new(Mutex::new(0));
        let p2 = pages.clone();
        let f = fake(move |r: &Req| {
            if r.path.starts_with("/api/v3/history") {
                *p2.lock().unwrap() += 1;
                let rec = if r.path.contains("page=1&") {
                    json!([{"movieId": 99, "downloadId": "SOMETHINGELSE"}])
                } else {
                    json!([{"movieId": 10, "downloadId": H.to_lowercase()}])
                };
                return ok(json!({"totalRecords": 2, "records": rec}));
            }
            status(404)
        })
        .await;
        let (a, _d) = app(&f.base, false, json!({}));
        let r = Arr::radarr(a.services.radarr.c.clone()).history_for_download(H).await.unwrap();
        assert_eq!(r, vec![json!({"movieId": 10, "downloadId": H.to_lowercase()})]);
        assert_eq!(*pages.lock().unwrap(), 2);
    }

    #[tokio::test]
    async fn wrong_category_or_path_keeps() {
        for t in [
            torrent("tv", "stalledUP", 999_999, 5.0),
            {
                let mut t = torrent("radarr", "stalledUP", 999_999, 5.0);
                t["content_path"] = json!("D:\\Media\\Movies\\Dune (2021)");
                t
            },
            {
                let mut t = torrent("radarr", "stalledUP", 999_999, 5.0);
                t["content_path"] = json!("D:\\Media\\Downloads\\..\\Movies\\Dune");
                t
            },
            {
                let mut t = torrent("radarr", "stalledUP", 999_999, 5.0);
                t["save_path"] = json!("D:\\Media\\DownloadsX");
                t
            },
        ] {
            let mut w = world();
            *w.plex_movie_views.get_mut().unwrap() = 1;
            *w.torrent.get_mut().unwrap() = t;
            let (f, a, _w, mut k) = setup(w, false).await;
            at(&a, &mut k, 0.0).await;
            assert!(deletes(&f).is_empty());
        }
    }

    #[tokio::test]
    async fn ratio_boost_category_is_never_touched() {
        // A FileList torrent of the ratio boost (category `ratio`, under the downloads root),
        // H&R long done and "watched": the seed keeper keeps it; the ratio boost owns it.
        let mut w = world();
        *w.plex_movie_views.get_mut().unwrap() = 1;
        let mut t = torrent("ratio", "stalledUP", 999_999, 5.0);
        t["content_path"] = json!("D:\\Media\\Downloads\\ratio\\Dune.2021.2160p");
        t["save_path"] = json!("D:\\Media\\Downloads\\ratio");
        *w.torrent.get_mut().unwrap() = t;
        let (f, a, _w, mut k) = setup(w, false).await;
        at(&a, &mut k, 0.0).await;
        at(&a, &mut k, 400.0).await;
        assert!(deletes(&f).is_empty());
        assert!(f.find("GET", "/api/v3/").is_empty(), "never mapped to Radarr/Sonarr");
    }

    #[tokio::test]
    async fn sonarr_all_episodes_watched_deletes_one_unwatched_keeps() {
        for (watched, expect) in [(vec![1, 2], 1), (vec![1], 0)] {
            let mut w = world();
            w.sonarr_eps_watched = watched;
            let mut t = torrent("sonarr", "stalledUP", 999_999, 0.0);
            t["content_path"] = json!("D:\\Media\\Downloads\\sonarr\\Show.S01");
            t["save_path"] = json!("D:\\Media\\Downloads\\sonarr");
            *w.torrent.get_mut().unwrap() = t;
            let (f, a, _w, mut k) = setup(w, false).await;
            at(&a, &mut k, 0.0).await;
            assert_eq!(deletes(&f).len(), expect);
            if expect == 0 {
                assert_eq!(entry(&a)["episode_ids"], json!([41, 42]));
                assert_eq!(entry(&a)["series_id"], json!(4));
                assert_eq!(entry(&a)["tvdb_id"], json!(77));
            }
        }
    }

    #[tokio::test]
    async fn ledger_survives_a_restart() {
        let (_f, a, _w, mut k) = setup(world(), false).await;
        at(&a, &mut k, 0.0).await;
        at(&a, &mut k, 300.0).await;
        // A new process: new keeper, snapshot cache cleared, qBittorrent lost seeding_time.
        snapshots().lock().unwrap().remove(&ledger_path(&a));
        assert_eq!(snapshot(&a)[H].seconds, 1300.0);
        let mut k2 = Keeper::new(&a);
        at(&a, &mut k2, 600.0).await; // first tick of the new process: +0
        at(&a, &mut k2, 900.0).await;
        assert_eq!(entry(&a)["seconds"], json!(1600.0));
        let text = std::fs::read_to_string(ledger_path(&a)).unwrap();
        assert!(text.starts_with("{\n  \"torrents\": {"), "{text}");
        assert!(!text.contains("filelist"), "tracker URLs never stored");
    }

    #[tokio::test]
    async fn dry_run_never_deletes() {
        let (f, a, w, mut k) = setup(world(), true).await;
        *w.plex_movie_views.lock().unwrap() = 1;
        set_entry(&a, json!({"seconds": HR_SECONDS + 1.0, "last_tick": 0.0}));
        at(&a, &mut k, 300.0).await;
        assert!(f.mutations().is_empty(), "{:?}", f.mutations());
        assert!(entry(&a).is_object());
    }

    #[tokio::test]
    async fn logs_in_on_403_and_retries() {
        let f = fake(|r: &Req| {
            if r.path == "/api/v2/auth/login" {
                return (200, "Ok.".into(), vec![("Set-Cookie".into(), "SID=s3cr3t; HttpOnly; path=/".into())]);
            }
            if r.header("cookie") == Some("SID=s3cr3t") {
                return ok(json!([]));
            }
            status(403)
        })
        .await;
        let (a, _d) = app(&f.base, false, json!({}));
        let q = QbitJobs::new(a.services.qbittorrent.c.clone());
        assert_eq!(q.torrents().await.unwrap(), Vec::<Value>::new());
        let login = f.find("POST", "/api/v2/auth/login");
        assert_eq!(login.len(), 1);
        assert_eq!(login[0].body, "username=admin&password=x");
        assert_eq!(login[0].header("referer"), Some(f.base.as_str()));
    }

    /// Link counts by lower-cased path; a missing path is an open error.
    struct FakeLinks(HashMap<String, u32>);

    impl LinkCounter for FakeLinks {
        fn links(&self, path: &Path) -> Result<u32, String> {
            self.0.get(&path_key(&path.to_string_lossy())).copied().ok_or_else(|| "FileNotFoundError".into())
        }
    }

    const MAIN: &str = r"D:\Media\Downloads\radarr\Dune.2021.2160p\Dune.mkv";
    const SAMPLE: &str = r"D:\Media\Downloads\radarr\Dune.2021.2160p\Sample\s.mkv";

    fn links(main: Option<u32>, sample: Option<u32>) -> Box<FakeLinks> {
        let mut m = HashMap::new();
        if let Some(c) = main {
            m.insert(path_key(MAIN), c);
        }
        if let Some(c) = sample {
            m.insert(path_key(SAMPLE), c);
        }
        Box::new(FakeLinks(m))
    }

    #[test]
    fn link_count_decision_table() {
        let names = vec!["Dune.2021.2160p/Dune.mkv".to_string(), "Dune.2021.2160p/Sample/s.mkv".to_string()];
        let (save, content, root) = (r"D:\Media\Downloads\radarr\\", r"D:\Media\Downloads\radarr\Dune.2021.2160p", r"D:\Media\Downloads");
        let chk = |l: &FakeLinks, n: &[String]| no_library_copy(save, content, root, n, l);
        assert_eq!(chk(&links(Some(1), Some(1)), &names), Ok(()));
        assert!(chk(&links(Some(2), Some(1)), &names).unwrap_err().contains("2 links"));
        assert!(chk(&links(Some(1), Some(3)), &names).is_err());
        assert!(chk(&links(Some(1), None), &names).unwrap_err().contains("FileNotFoundError"));
        assert!(chk(&links(Some(1), Some(1)), &[]).is_err());
        let outside = vec!["../../Movies/Dune/Dune.mkv".to_string()];
        assert!(chk(&links(Some(1), Some(1)), &outside).unwrap_err().contains("outside"));
        let other = vec!["Other/x.mkv".to_string()];
        assert!(chk(&links(Some(1), Some(1)), &other).unwrap_err().contains("outside"));
        // A single-file torrent: content_path is the file itself.
        let single = vec!["Dune.mkv".to_string()];
        let mut m = HashMap::new();
        m.insert(path_key(r"D:\Media\Downloads\radarr\Dune.mkv"), 1);
        assert_eq!(no_library_copy(save, r"D:\Media\Downloads\radarr\Dune.mkv", root, &single, &FakeLinks(m)), Ok(()));
    }

    #[test]
    fn win32_link_count_reader() {
        let d = crate::jobs::testutil::temp_dir("links");
        let a = d.join("a.mkv");
        std::fs::write(&a, b"x").unwrap();
        assert_eq!(Win32Links.links(&a), Ok(1));
        std::fs::hard_link(&a, d.join("b.mkv")).unwrap();
        assert_eq!(Win32Links.links(&a), Ok(2));
        assert_eq!(Win32Links.links(&d.join("b.mkv")), Ok(2));
        assert!(Win32Links.links(&d.join("missing.mkv")).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    async fn unmapped_tick(dry: bool, l: Box<FakeLinks>, history: Resp, queue: Resp) -> (Fake, Arc<AppState>) {
        let w = world();
        *w.radarr_history.lock().unwrap() = history;
        *w.queue.lock().unwrap() = queue;
        let (f, a, _w, mut k) = setup(w, dry).await;
        k.links = l;
        set_entry(&a, json!({"seconds": HR_SECONDS + 1.0, "last_tick": 0.0}));
        at(&a, &mut k, 300.0).await;
        (f, a)
    }

    fn empty_queue() -> Resp {
        hist(json!([{"downloadId": "OTHER"}]))
    }

    #[tokio::test]
    async fn unmapped_with_no_library_copy_is_deleted() {
        let (f, a) = unmapped_tick(false, links(Some(1), Some(1)), hist(json!([])), empty_queue()).await;
        assert_eq!(deletes(&f).len(), 1);
        assert_eq!(entry(&a), Value::Null);
        assert!(!f.find("GET", "/api/v3/queue").is_empty());
    }

    #[tokio::test]
    async fn unmapped_but_in_the_queue_or_queue_error_is_kept() {
        for q in [
            hist(json!([{"downloadId": "x"}, {"downloadId": H.to_uppercase()}])),
            status(500),
            ok(json!({"records": []})), // no totalRecords
        ] {
            let (f, _a) = unmapped_tick(false, links(Some(1), Some(1)), hist(json!([])), q).await;
            assert!(deletes(&f).is_empty());
            assert!(f.find("GET", "/api/v2/torrents/files").is_empty());
        }
    }

    #[tokio::test]
    async fn unmapped_with_a_library_link_or_missing_file_is_kept() {
        for l in [links(Some(2), Some(1)), links(Some(1), None), links(None, None)] {
            let (f, _a) = unmapped_tick(false, l, hist(json!([])), empty_queue()).await;
            assert!(deletes(&f).is_empty());
        }
    }

    #[tokio::test]
    async fn unmapped_but_hr_pending_is_kept() {
        let w = world();
        *w.radarr_history.lock().unwrap() = hist(json!([]));
        let (f, a, _w, mut k) = setup(w, false).await;
        k.links = links(Some(1), Some(1));
        at(&a, &mut k, 0.0).await;
        assert!(deletes(&f).is_empty());
        assert!(f.find("GET", "/api/v2/torrents/files").is_empty());
    }

    #[tokio::test]
    async fn fallback_never_applies_to_known_or_errored_mappings() {
        // Known mapping, unwatched: kept even with link count 1.
        let (f, _a) = unmapped_tick(false, links(Some(1), Some(1)), dune_history(), empty_queue()).await;
        assert!(deletes(&f).is_empty());
        assert!(f.find("GET", "/api/v2/torrents/files").is_empty());
        // History error: kept.
        let (f, _a) = unmapped_tick(false, links(Some(1), Some(1)), status(500), empty_queue()).await;
        assert!(deletes(&f).is_empty());
        // History with records but no movie id: kept.
        let recs = hist(json!([{"eventType": "grabbed", "downloadId": H.to_uppercase()}]));
        let (f, _a) = unmapped_tick(false, links(Some(1), Some(1)), recs, empty_queue()).await;
        assert!(deletes(&f).is_empty());
    }

    #[tokio::test]
    async fn unmapped_dry_run_only_logs() {
        crate::log::start_capture();
        let (f, _a) = unmapped_tick(true, links(Some(1), Some(1)), hist(json!([])), empty_queue()).await;
        assert!(f.mutations().is_empty());
        assert!(crate::log::captured().iter().any(|l| l.contains("dry-run: would delete torrent 'Dune.2021.2160p'") && l.contains("no library copy (link count 1)")));
    }

    /// The tick hands the H&R guard its inputs: ledger seconds, `added_on`, the short title;
    /// only radarr / sonarr / ratio; nothing when qBittorrent fails (the old report stays).
    #[tokio::test]
    async fn guard_inputs_from_the_tick() {
        let w = world();
        w.torrent.lock().unwrap()["added_on"] = json!(5_000);
        let (_f, a, w, mut k) = setup(w, true).await;
        at(&a, &mut k, 10_000.0).await;
        let r = a.hr_report.lock().unwrap().clone().unwrap();
        assert_eq!(r.at, 10_000.0);
        assert_eq!(r.inputs, vec![HrInput { hash: H.into(), title: "Dune (2021)".into(), added_on: 5_000, seeded: 1000.0, ratio: 0.1 }]);
        // The ratio boost's category counts too; any other does not.
        *w.torrent.lock().unwrap() = json!({"hash": H, "name": "X.S01E01.1080p.WEB-GRP", "category": "ratio", "state": "uploading",
                                             "progress": 1.0, "ratio": 0.3, "seeding_time": 50, "added_on": 6_000});
        at(&a, &mut k, 10_300.0).await;
        let r = a.hr_report.lock().unwrap().clone().unwrap();
        assert_eq!((r.inputs.len(), r.inputs[0].title.as_str()), (1, "X S01E01"));
        w.torrent.lock().unwrap()["category"] = json!("tv");
        at(&a, &mut k, 10_600.0).await;
        assert!(a.hr_report.lock().unwrap().as_ref().unwrap().inputs.is_empty());
        // Off in the config: nothing is published.
        let w2 = Arc::new(world());
        let f2 = serve(w2).await;
        let (a2, _d) = app(&f2.base, true, json!({"jobs": {"hr_guard": {"enabled": false}}}));
        let mut k2 = Keeper::new(&a2);
        at(&a2, &mut k2, 1.0).await;
        assert!(a2.hr_report.lock().unwrap().is_none());
    }

    /// A torrent at risk sends one "Seed FileList" ntfy and marks it for the local day.
    #[tokio::test]
    async fn guard_notifies_once_a_day() {
        let w = world();
        let now = crate::jobs::common::unix_now();
        w.torrent.lock().unwrap()["added_on"] = json!(now as i64 - 3600);
        w.torrent.lock().unwrap()["seeding_time"] = json!(60);
        let w = Arc::new(w);
        let f = fake({
            let w = w.clone();
            move |r: &Req| {
                if r.path == "/" {
                    return ok(json!({"id": "x"}));
                }
                if r.path == "/api/v2/torrents/info" {
                    return ok(json!([w.torrent.lock().unwrap().clone()]));
                }
                if r.path.starts_with("/api/v2/torrents/trackers") {
                    return ok(json!([{"url": "https://reactor.filelist.io/x/announce", "status": 2}]));
                }
                status(500) // Radarr etc.: unknown mapping, kept
            }
        })
        .await;
        // The PC is never on: every torrent with time owed is at risk.
        let cfg = json!({"jobs": {"hr_guard": {"schedule": {"weekday": ["00:00", "00:00"], "weekend": ["00:00", "00:00"]}}}});
        let (a, _d) = app(&f.base, true, cfg);
        let mut k = Keeper::new(&a);
        at(&a, &mut k, now).await;
        let sent: Vec<Req> = f.find("POST", "/").into_iter().filter(|r| r.path == "/").collect();
        assert_eq!(sent.len(), 1);
        let body: Value = serde_json::from_str(&sent[0].body).unwrap();
        assert_eq!(body["title"], json!("Seed FileList"));
        assert!(body["message"].as_str().unwrap().starts_with("Dune (2021) mai are nevoie de 49\u{a0}h de seed până "), "{body}");
        let st = a.state_file.load();
        assert_eq!(st["hr_guard"]["notified"][H], json!(hr_guard::local_date(&hr_guard::SystemTz, now as i64)));
        at(&a, &mut k, now + 300.0).await;
        assert_eq!(f.find("POST", "/").iter().filter(|r| r.path == "/").count(), 1, "once per torrent per day");
    }

    #[test]
    fn pure_rules() {
        assert_eq!(accrue(10.0, Some(0.0), 5000.0, true, true), 10.0 + MAX_TICK_SECONDS);
        assert_eq!(accrue(10.0, Some(100.0), 50.0, true, true), 10.0);
        assert_eq!(accrue(10.0, Some(0.0), 300.0, false, true), 10.0);
        assert_eq!(accrue(10.0, Some(0.0), 300.0, true, false), 10.0);
        assert_eq!(accrue(10.0, None, 300.0, true, true), 10.0);
        assert_eq!(MAX_TICK_SECONDS, INTERVAL.as_secs_f64() + 30.0);
        assert!(hr_done(HR_SECONDS, 0.0) && hr_done(0.0, 1.0) && !hr_done(48.0 * 3600.0, 0.99));
        assert!(under_root("d:/media/downloads/radarr/x", "D:\\Media\\Downloads"));
        assert!(!under_root("D:\\Media\\Downloads", "D:\\Media\\Downloads"));
        assert!(!under_root("D:\\Media\\DownloadsX\\a", "D:\\Media\\Downloads"));
        assert!(!under_root("", "D:\\Media\\Downloads"));
    }
}
