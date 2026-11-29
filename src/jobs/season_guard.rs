//! Season guard, every 30 seconds, first run 20 seconds after start (on by default; off with
//! `jobs.season_guard.enabled: false`): checks what Sonarr grabs before it touches FileList.
//!
//! Sonarr monitors one season at a time, but XEM scene numbering can make a search grab the
//! wrong one (Lupin: TVDB S01E06-10 is scene S02, so a search for S01 took the real Season 2
//! pack). Deleting a torrent mid-download risks a FileList hit & run, so Sonarr adds its
//! torrents to qBittorrent **stopped** (its download client's "Initial State"), and this job
//! decides while it is still at 0 bytes and has never announced to the tracker.
//!
//! ## Each tick
//! 1. qBittorrent: the torrents of the category `sonarr` that are stopped (`stoppedDL`, 4.x
//!    `pausedDL`) with `downloaded == 0` and `progress == 0`. None: nothing else (no Sonarr
//!    call). A torrent with any byte downloaded, of any other category, or started and then
//!    paused by hand never matches.
//! 2. Sonarr's queue (`GET /api/v3/queue?includeEpisode=true&includeSeries=true`, all pages),
//!    matched by `downloadId` == the hash (any case), and the episodes it maps to:
//!    - every episode monitored (and its season monitored, when the series lists its
//!      seasons): the torrent is started (`POST /api/v2/torrents/start`, `/resume` on 4.x);
//!    - any episode or season not monitored: its queue items are removed with
//!      `DELETE /api/v3/queue/bulk?removeFromClient=true&blocklist=true&skipRedownload=true`
//!      (still 0 bytes: the tracker never saw it), logged, and ntfy "Am oprit <serial>
//!      <release>: nu e sezonul curent (doar S01 e monitorizat)";
//!    - not in the queue (yet), no episode mapping, or any failed call: nothing this round.
//! 3. A torrent left unresolved for [`UNRESOLVED_SECS`] (15 min, counted in memory from the
//!    first tick that saw it) is started anyway, with a WARNING: a stuck download is worse
//!    than the rare wrong one.
//!
//! Dry-run (`app.dry_run`): only GETs; what would be started or removed is logged once.

use crate::app::AppState;
use crate::jobs::common::{job_bool, unix_now, Quiet};
use crate::jobs::Stop;
use crate::services::qbit_jobs::QbitJobs;
use crate::{log_info, log_warning};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

pub const INTERVAL: Duration = Duration::from_secs(30);
pub const FIRST_RUN: Duration = Duration::from_secs(20);
pub const JOB: &str = "season_guard";
/// Sonarr's qBittorrent category.
pub const CATEGORY: &str = "sonarr";
/// A stopped 0-byte torrent is started anyway after this long unresolved.
pub const UNRESOLVED_SECS: i64 = 15 * 60;

/// A stopped Sonarr torrent that has not downloaded a byte (it never announced).
pub fn is_held(t: &Value) -> bool {
    let s = |k: &str| t.get(k).and_then(Value::as_str).unwrap_or("");
    let n = |k: &str| t.get(k).and_then(Value::as_f64);
    s("category") == CATEGORY
        && matches!(s("state"), "stoppedDL" | "pausedDL")
        && n("downloaded") == Some(0.0)
        && n("progress").is_some_and(|p| p <= 0.0)
        && !s("hash").is_empty()
}

/// What to do with one held torrent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Every mapped episode is monitored.
    Start,
    /// Some episode or season is not monitored: remove these queue ids.
    Remove { ids: Vec<i64>, series: String, release: String, monitored_seasons: Vec<i64> },
    /// Not in the queue, or no episode mapping: wait.
    Unknown,
}

/// The queue records of one download (`downloadId` == `hash`, any case).
pub fn records_of<'a>(queue: &'a [Value], hash: &str) -> Vec<&'a Value> {
    queue
        .iter()
        .filter(|r| r.get("downloadId").and_then(Value::as_str).is_some_and(|d| d.trim().eq_ignore_ascii_case(hash.trim())))
        .collect()
}

/// The seasons a series record marks monitored (season 0 left out), or None when it does not
/// list them.
fn monitored_seasons(series: Option<&Value>) -> Option<Vec<i64>> {
    let seasons = series?.get("seasons")?.as_array()?;
    Some(
        seasons
            .iter()
            .filter(|s| s.get("monitored").and_then(Value::as_bool) == Some(true))
            .filter_map(|s| s.get("seasonNumber").and_then(Value::as_i64))
            .filter(|n| *n > 0)
            .collect(),
    )
}

/// The decision for the queue records of one torrent (pure). Every record must carry its
/// episode (`episode.monitored`, `episode.seasonNumber`) and an id, else Unknown.
pub fn decide(records: &[&Value]) -> Decision {
    if records.is_empty() {
        return Decision::Unknown;
    }
    let mut ids = Vec::new();
    let mut wrong = false;
    for r in records {
        let (Some(id), Some(ep)) = (r.get("id").and_then(Value::as_i64), r.get("episode")) else { return Decision::Unknown };
        let (Some(monitored), Some(season)) = (
            ep.get("monitored").and_then(Value::as_bool),
            ep.get("seasonNumber").and_then(Value::as_i64).or_else(|| r.get("seasonNumber").and_then(Value::as_i64)),
        ) else {
            return Decision::Unknown;
        };
        let season_ok = match r.get("series").and_then(|s| s.get("seasons")).and_then(Value::as_array) {
            Some(list) => list
                .iter()
                .find(|s| s.get("seasonNumber").and_then(Value::as_i64) == Some(season))
                .and_then(|s| s.get("monitored").and_then(Value::as_bool))
                .unwrap_or(false),
            None => true,
        };
        if !monitored || !season_ok {
            wrong = true;
        }
        ids.push(id);
    }
    if !wrong {
        return Decision::Start;
    }
    let first = records[0];
    let text = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or("").trim().to_string();
    let series = text(first.get("series").and_then(|s| s.get("title")));
    let release = text(first.get("title"));
    let ids: Vec<i64> = ids.into_iter().collect::<BTreeSet<_>>().into_iter().collect();
    Decision::Remove { ids, series, release, monitored_seasons: monitored_seasons(first.get("series")).unwrap_or_default() }
}

/// "(doar S01 e monitorizat)", "(doar S01, S02 sunt monitorizate)", "(niciun sezon nu e
/// monitorizat)".
pub fn seasons_text(seasons: &[i64]) -> String {
    let list: Vec<String> = seasons.iter().map(|n| format!("S{n:02}")).collect();
    match list.len() {
        0 => "(niciun sezon nu e monitorizat)".into(),
        1 => format!("(doar {} e monitorizat)", list[0]),
        _ => format!("(doar {} sunt monitorizate)", list.join(", ")),
    }
}

/// The ntfy text of a removed grab.
pub fn removed_text(series: &str, release: &str, seasons: &[i64]) -> String {
    let what = [series, release].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" ");
    format!("Am oprit {}: nu e sezonul curent {}", if what.is_empty() { "un torrent Sonarr" } else { &what }, seasons_text(seasons))
}

pub struct Guard {
    pub qbit: QbitJobs,
    quiet: Quiet,
    /// Lower-case hash -> unix time of the first tick that saw it held.
    first_seen: HashMap<String, i64>,
}

impl Guard {
    pub fn new(app: &AppState) -> Guard {
        Guard { qbit: QbitJobs::new(app.services.qbittorrent.c.clone()), quiet: Quiet::default(), first_seen: HashMap::new() }
    }
}

/// Start the loop.
pub fn spawn(app: Arc<AppState>, mut stop: Stop) {
    tokio::spawn(async move {
        if stop.sleep(FIRST_RUN).await {
            return;
        }
        let mut g = Guard::new(&app);
        loop {
            tick(&app, &mut g, unix_now() as i64).await;
            if stop.sleep(INTERVAL).await {
                return;
            }
        }
    });
}

/// One run at `now` (unix seconds).
pub async fn tick(app: &AppState, g: &mut Guard, now: i64) {
    if !job_bool(app, JOB, "enabled", true) {
        return;
    }
    let torrents = match g.qbit.torrents().await {
        Ok(t) => {
            if g.quiet.clear("qbit") {
                log_info!("season guard: qBittorrent reachable again");
            }
            t
        }
        Err(e) => {
            g.quiet.warn("qbit", format!("season guard: qBittorrent failed, nothing done: {e}"));
            return;
        }
    };
    let held: Vec<(String, String)> = torrents
        .iter()
        .filter(|t| is_held(t))
        .map(|t| {
            let s = |k: &str| t.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            (s("hash").to_ascii_lowercase(), s("name"))
        })
        .collect();
    g.first_seen.retain(|h, _| held.iter().any(|(x, _)| x == h));
    if held.is_empty() {
        return;
    }
    for (hash, _) in &held {
        g.first_seen.entry(hash.clone()).or_insert(now);
    }
    let queue = match app.services.sonarr.arr().queue_with_episodes().await {
        Ok(q) => {
            if g.quiet.clear("sonarr") {
                log_info!("season guard: Sonarr reachable again");
            }
            Some(q)
        }
        Err(e) => {
            g.quiet.warn("sonarr", format!("season guard: Sonarr queue failed, {} stopped torrent(s) wait: {e}", held.len()));
            None
        }
    };
    for (hash, name) in &held {
        let decision = queue.as_deref().map(|q| decide(&records_of(q, hash))).unwrap_or(Decision::Unknown);
        match decision {
            Decision::Start => start(app, g, hash, name, false).await,
            Decision::Remove { ids, series, release, monitored_seasons } => {
                remove(app, g, hash, name, &ids, &series, &release, &monitored_seasons).await
            }
            Decision::Unknown => {
                let since = now - g.first_seen.get(hash).copied().unwrap_or(now);
                if since >= UNRESOLVED_SECS {
                    start(app, g, hash, name, true).await;
                } else {
                    g.quiet.info(&format!("wait-{hash}"), format!("season guard: '{name}' is not in Sonarr's queue yet, kept stopped"));
                }
            }
        }
    }
}

/// Start one held torrent (`timeout`: unresolved for 15 min).
async fn start(app: &AppState, g: &mut Guard, hash: &str, name: &str, timeout: bool) {
    let why = if timeout { "unresolved for 15 min, started anyway" } else { "every episode is monitored" };
    let key = format!("start-{hash}");
    if app.dry_run {
        g.quiet.info(&key, format!("season guard (dry-run): would start '{name}' ({why})"));
        return;
    }
    if let Err(e) = g.qbit.start(hash).await {
        g.quiet.warn(&key, format!("season guard: starting '{name}' failed, kept stopped: {e}"));
        return;
    }
    g.quiet.clear(&key);
    g.quiet.clear(&format!("wait-{hash}"));
    g.first_seen.remove(hash);
    if timeout {
        log_warning!("season guard: started '{name}' ({why})");
    } else {
        log_info!("season guard: started '{name}' ({why})");
    }
}

/// Remove the queue items of one held torrent (wrong season), with a blocklist.
#[allow(clippy::too_many_arguments)]
async fn remove(app: &AppState, g: &mut Guard, hash: &str, name: &str, ids: &[i64], series: &str, release: &str, seasons: &[i64]) {
    let key = format!("rm-{hash}");
    let what = format!("'{name}' ({series}, queue {ids:?}, monitored seasons {seasons:?})");
    if app.dry_run {
        g.quiet.info(&key, format!("season guard (dry-run): would remove and blocklist {what}"));
        return;
    }
    if let Err(e) = app.services.sonarr.arr().queue_remove_blocklist(ids).await {
        g.quiet.warn(&key, format!("season guard: removing {what} failed, kept stopped: {e}"));
        return;
    }
    g.quiet.clear(&key);
    g.quiet.clear(&format!("wait-{hash}"));
    g.first_seen.remove(hash);
    log_info!("season guard: removed and blocklisted {what}: not a monitored season, never started");
    let release = if release.is_empty() { name } else { release };
    let msg = removed_text(series, release, seasons);
    app.notifier.send("Sonarr", &msg, Some(vec!["no_entry".into()]), None, crate::services::ntfy::TIMEOUT).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::testutil::{app, fake, ok, status, Fake, Req};
    use serde_json::json;
    use std::sync::Mutex;

    const NOW: i64 = 1_800_000_000;
    const H1: &str = "aaaa000000000000000000000000000000000001";
    const H2: &str = "bbbb000000000000000000000000000000000002";

    fn held(hash: &str, name: &str) -> Value {
        json!({"hash": hash, "name": name, "category": "sonarr", "state": "stoppedDL", "progress": 0, "downloaded": 0})
    }

    fn series() -> Value {
        json!({"title": "Lupin", "seasons": [{"seasonNumber": 0, "monitored": false}, {"seasonNumber": 1, "monitored": true},
                                              {"seasonNumber": 2, "monitored": false}]})
    }

    fn rec(id: i64, hash: &str, season: i64, monitored: bool) -> Value {
        json!({"id": id, "downloadId": hash.to_uppercase(), "title": "Lupin.S02.2160p.NF.WEB-DL", "seasonNumber": season,
               "episode": {"id": 100 + id, "seasonNumber": season, "episodeNumber": id, "monitored": monitored},
               "series": series()})
    }

    #[test]
    fn held_means_a_stopped_untouched_sonarr_torrent() {
        assert!(is_held(&held(H1, "A")));
        let mut old = held(H1, "A");
        old["state"] = json!("pausedDL");
        assert!(is_held(&old), "qBittorrent 4.x");
        for (k, v) in [("category", json!("radarr")), ("category", json!("ratio")), ("state", json!("downloading")),
                       ("state", json!("stoppedUP")), ("downloaded", json!(1)), ("progress", json!(0.01))] {
            let mut t = held(H1, "A");
            t[k] = v.clone();
            assert!(!is_held(&t), "{k} = {v}");
        }
        let mut no_bytes_field = held(H1, "A");
        no_bytes_field.as_object_mut().unwrap().remove("downloaded");
        assert!(!is_held(&no_bytes_field), "unknown bytes: never touched");
    }

    #[test]
    fn decisions() {
        let q = vec![rec(1, H1, 1, true), rec(2, H1, 1, true), rec(3, H2, 2, false), rec(4, H2, 2, false)];
        assert_eq!(decide(&records_of(&q, H1)), Decision::Start);
        assert_eq!(
            decide(&records_of(&q, H2)),
            Decision::Remove { ids: vec![3, 4], series: "Lupin".into(), release: "Lupin.S02.2160p.NF.WEB-DL".into(), monitored_seasons: vec![1] }
        );
        assert_eq!(decide(&records_of(&q, "cccc")), Decision::Unknown, "not in the queue");
        // An episode monitored in an unmonitored season is still the wrong season.
        let odd = [rec(5, H1, 2, true)];
        assert!(matches!(decide(&odd.iter().collect::<Vec<_>>()), Decision::Remove { .. }));
        // One unmonitored episode in the pack: removed.
        let mixed = [rec(6, H1, 1, true), rec(7, H1, 1, false)];
        assert!(matches!(decide(&mixed.iter().collect::<Vec<_>>()), Decision::Remove { .. }));
        // No episode mapping: wait.
        let mut bare = rec(8, H1, 1, true);
        bare.as_object_mut().unwrap().remove("episode");
        assert_eq!(decide(&[&bare]), Decision::Unknown);
        // Without the series' seasons only the episode decides.
        let mut no_series = rec(9, H1, 1, true);
        no_series.as_object_mut().unwrap().remove("series");
        assert_eq!(decide(&[&no_series]), Decision::Start);
        assert_eq!(seasons_text(&[1]), "(doar S01 e monitorizat)");
        assert_eq!(seasons_text(&[1, 2]), "(doar S01, S02 sunt monitorizate)");
        assert_eq!(seasons_text(&[]), "(niciun sezon nu e monitorizat)");
        assert_eq!(removed_text("Lupin", "Lupin.S02", &[1]), "Am oprit Lupin Lupin.S02: nu e sezonul curent (doar S01 e monitorizat)");
    }

    // -- the tick against a fake qBittorrent + Sonarr + ntfy ----------------------------------

    struct World {
        torrents: Mutex<Vec<Value>>,
        queue: Mutex<Vec<Value>>,
        start_404: bool,
    }

    fn world(torrents: Vec<Value>, queue: Vec<Value>) -> Arc<World> {
        Arc::new(World { torrents: Mutex::new(torrents), queue: Mutex::new(queue), start_404: false })
    }

    async fn serve(w: Arc<World>) -> Fake {
        fake(move |r: &Req| {
            match (r.method.as_str(), r.path.split('?').next().unwrap_or("")) {
                ("GET", "/api/v2/torrents/info") => ok(json!(w.torrents.lock().unwrap().clone())),
                ("POST", "/api/v2/torrents/start") if w.start_404 => status(404),
                ("POST", "/api/v2/torrents/start") | ("POST", "/api/v2/torrents/resume") => (200, String::new(), vec![]),
                ("GET", "/api/v3/queue") => {
                    if r.header("x-api-key") != Some("sonarr-key") {
                        return status(401);
                    }
                    let q = w.queue.lock().unwrap().clone();
                    ok(json!({"page": 1, "pageSize": 200, "totalRecords": q.len(), "records": q}))
                }
                ("DELETE", "/api/v3/queue/bulk") => (200, String::new(), vec![]),
                ("POST", "/") => ok(json!({})),
                _ => status(404),
            }
        })
        .await
    }

    async fn run(w: &Arc<World>, dry: bool, g: Option<Guard>, now: i64) -> (Fake, Arc<AppState>, Guard) {
        let f = serve(w.clone()).await;
        let (a, _d) = app(&f.base, dry, json!({}));
        let mut g = match g {
            Some(mut g) => {
                g.qbit = QbitJobs::new(a.services.qbittorrent.c.clone());
                g
            }
            None => Guard::new(&a),
        };
        tick(&a, &mut g, now).await;
        (f, a, g)
    }

    fn paths(f: &Fake) -> Vec<String> {
        f.requests().iter().map(|r| format!("{} {}", r.method, r.path.split('?').next().unwrap_or(""))).collect()
    }

    #[tokio::test]
    async fn nothing_held_means_no_sonarr_call() {
        let mut started = held(H1, "Started.S01E01");
        started["downloaded"] = json!(5_000_000);
        started["progress"] = json!(0.1);
        let mut radarr = held(H2, "Movie.2024");
        radarr["category"] = json!("radarr");
        let w = world(vec![started, radarr, json!({"hash": "cc", "category": "sonarr", "state": "downloading", "progress": 0, "downloaded": 0})],
                      vec![rec(1, H1, 2, false)]);
        let (f, _a, _g) = run(&w, false, None, NOW).await;
        assert_eq!(paths(&f), ["GET /api/v2/torrents/info"]);
    }

    #[tokio::test]
    async fn all_monitored_is_started() {
        crate::log::start_capture();
        let w = world(vec![held(H1, "Lupin.S01E05")], vec![rec(1, H1, 1, true)]);
        let (f, _a, g) = run(&w, false, None, NOW).await;
        let starts = f.find("POST", "/api/v2/torrents/start");
        assert_eq!(starts.len(), 1);
        assert_eq!(starts[0].body, format!("hashes={H1}"));
        assert!(f.find("DELETE", "/api/v3/queue/bulk").is_empty());
        assert!(f.find("GET", "/api/v3/queue")[0].path.contains("includeEpisode=true"));
        assert!(g.first_seen.is_empty());
        assert!(crate::log::captured().iter().any(|l| l.contains("season guard: started 'Lupin.S01E05' (every episode is monitored)")));
        // qBittorrent 4.x: /start is 404, /resume is used.
        let w = Arc::new(World { torrents: Mutex::new(vec![held(H1, "X")]), queue: Mutex::new(vec![rec(1, H1, 1, true)]), start_404: true });
        let (f, _a, _g) = run(&w, false, None, NOW).await;
        assert_eq!(f.find("POST", "/api/v2/torrents/resume").len(), 1);
    }

    #[tokio::test]
    async fn wrong_season_is_removed_with_a_blocklist_and_announced() {
        let w = world(vec![held(H2, "Lupin.S02.2160p.NF.WEB-DL")], vec![rec(3, H2, 2, false), rec(4, H2, 2, false), rec(1, H1, 1, true)]);
        let (f, _a, _g) = run(&w, false, None, NOW).await;
        let del = f.find("DELETE", "/api/v3/queue/bulk");
        assert_eq!(del.len(), 1);
        assert!(del[0].path.contains("removeFromClient=true&blocklist=true&skipRedownload=true"), "{}", del[0].path);
        assert_eq!(del[0].json(), json!({"ids": [3, 4]}));
        assert!(f.find("POST", "/api/v2/torrents/start").is_empty(), "never started");
        let note = f.find("POST", "/").into_iter().find(|r| r.path == "/").unwrap();
        assert!(note.body.contains("Am oprit Lupin Lupin.S02.2160p.NF.WEB-DL: nu e sezonul curent (doar S01 e monitorizat)"), "{}", note.body);
    }

    #[tokio::test]
    async fn unknown_waits_then_starts_after_15_minutes() {
        crate::log::start_capture();
        let w = world(vec![held(H1, "Not.Yet.In.Queue")], vec![rec(1, H2, 1, true)]);
        let (f, _a, g) = run(&w, false, None, NOW).await;
        assert!(f.mutations().is_empty(), "{:?}", paths(&f));
        let (f, _a, g) = run(&w, false, Some(g), NOW + UNRESOLVED_SECS - 1).await;
        assert!(f.mutations().is_empty());
        let (f, _a, g) = run(&w, false, Some(g), NOW + UNRESOLVED_SECS).await;
        assert_eq!(f.find("POST", "/api/v2/torrents/start").len(), 1);
        assert!(g.first_seen.is_empty());
        assert!(crate::log::captured().iter().any(|l| l.contains("WARNING") && l.contains("unresolved for 15 min, started anyway")),
                "{:?}", crate::log::captured());
        // Sonarr down: waits too, then the same timeout applies.
        let w = world(vec![held(H1, "Sonarr.Down")], vec![]);
        let f = fake(|r: &Req| match r.path.split('?').next().unwrap_or("") {
            "/api/v2/torrents/info" => ok(json!([held(H1, "Sonarr.Down")])),
            "/api/v3/queue" => status(500),
            _ => (200, String::new(), vec![]),
        })
        .await;
        let (a, _d) = app(&f.base, false, json!({}));
        let mut g = Guard::new(&a);
        tick(&a, &mut g, NOW).await;
        assert!(f.mutations().is_empty());
        tick(&a, &mut g, NOW + UNRESOLVED_SECS).await;
        assert_eq!(f.find("POST", "/api/v2/torrents/start").len(), 1);
        drop(w);
    }

    #[tokio::test]
    async fn dry_run_and_disabled() {
        let w = world(vec![held(H1, "A"), held(H2, "B")], vec![rec(1, H1, 1, true), rec(3, H2, 2, false)]);
        let (f, _a, _g) = run(&w, true, None, NOW).await;
        assert!(f.mutations().is_empty(), "{:?}", paths(&f));
        let f = serve(w.clone()).await;
        let (a, _d) = app(&f.base, false, json!({"jobs": {"season_guard": {"enabled": false}}}));
        tick(&a, &mut Guard::new(&a), NOW).await;
        assert!(f.requests().is_empty());
    }
}
