//! Fake status data and drawn posters for `--demo` (spec 8). No network,
//! no secrets. Posters are SVGs served from the same `/img/...` URLs the real app proxies.

use crate::logic::images::poster_url;
use crate::logic::torrents::{hr_warnings, mark_ratio, sort_torrents, summarize_torrent, torrent_title, torrent_title_map};
use serde_json::{json, Value};

/// radarr id -> (title, year, top colour, bottom colour, ink colour, serif)
pub const MOVIES: [(u32, &str, i64, &str, &str, &str, bool); 6] = [
    (1, "The Godfather", 1972, "#0B0A09", "#3A2A1A", "#E8DCC4", true),
    (2, "Dune: Part Two", 2024, "#C9772E", "#3B1D10", "#FFF1DE", false),
    (3, "Anatomy of a Fall", 2023, "#D9D4CA", "#7A7468", "#1C1B19", true),
    (4, "Past Lives", 2023, "#2E4A66", "#B9C6D2", "#0F1B27", true),
    (5, "The Odyssey", 2026, "#0D2233", "#5E7F86", "#EAF1F2", true),
    (6, "Perfect Days", 2023, "#3E5A3A", "#C9D3B0", "#14200F", true),
];

/// Plex rating key -> radarr id (the movie playing on the TV).
pub const PLEX_KEYS: [(&str, u32); 1] = [("101", 2)];

/// sonarr id -> (title, year, top colour, bottom colour, ink colour, serif): the Seriale tab.
pub const SERIES: [(u32, &str, i64, &str, &str, &str, bool); 5] = [
    (1, "Frieren: Beyond Journey's End", 2023, "#1F1B3A", "#6F6AA8", "#EEEAFB", true),
    (2, "Demon Slayer", 2019, "#4A1F2C", "#C98A7A", "#FBEDE6", false),
    (3, "Severance", 2022, "#0D2233", "#5E7F86", "#EAF1F2", false),
    (4, "Shōgun", 2024, "#0B0A09", "#3A2A1A", "#E8DCC4", true),
    (5, "The Bear", 2022, "#2E4A66", "#B9C6D2", "#0F1B27", true),
];

pub fn series(sid: u32) -> Option<&'static (u32, &'static str, i64, &'static str, &'static str, &'static str, bool)> {
    SERIES.iter().find(|s| s.0 == sid)
}

fn movie(rid: u32) -> Option<&'static (u32, &'static str, i64, &'static str, &'static str, &'static str, bool)> {
    MOVIES.iter().find(|m| m.0 == rid)
}

/// `xml.sax.saxutils.escape`.
fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn lines(title: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for w in title.to_uppercase().split_whitespace() {
        if !cur.is_empty() && cur.chars().count() + 1 + w.chars().count() > width {
            out.push(std::mem::take(&mut cur));
            cur = w.to_string();
        } else {
            cur = format!("{cur} {w}").trim().to_string();
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out.truncate(4);
    out
}

/// A drawn 2:3 poster with the title.
pub fn poster_svg(title: &str, top: &str, bottom: &str, ink: &str, serif: bool) -> Vec<u8> {
    let lines = lines(title, 10);
    let longest = lines.iter().map(|l| l.chars().count()).max().unwrap_or(1);
    let fs = ((88.0 / longest as f64 - 1.0) / 0.72).clamp(8.0, 17.0);
    let y0 = 110.0 - (lines.len() as f64 - 1.0) * fs * 0.55;
    let family = if serif { "Georgia, serif" } else { "Arial Black, Arial, sans-serif" };
    let text: String = lines
        .iter()
        .enumerate()
        .map(|(i, line)| {
            format!(
                "<text x=\"50\" y=\"{:.1}\" text-anchor=\"middle\" font-family=\"{family}\" font-size=\"{fs:.1}\" font-weight=\"700\" \
                 letter-spacing=\"1\" fill=\"{ink}\">{}</text>",
                y0 + i as f64 * fs * 1.1,
                escape(line)
            )
        })
        .collect();
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 100 150\" width=\"240\" height=\"360\">\
         <defs><linearGradient id=\"g\" x1=\"0\" y1=\"0\" x2=\"0\" y2=\"1\"><stop offset=\"0\" stop-color=\"{top}\"/>\
         <stop offset=\"1\" stop-color=\"{bottom}\"/></linearGradient></defs>\
         <rect width=\"100\" height=\"150\" fill=\"url(#g)\"/>\
         <circle cx=\"50\" cy=\"56\" r=\"22\" fill=\"{ink}\" opacity=\".14\"/>{text}</svg>"
    )
    .into_bytes()
}

/// A drawn 16:9 backdrop: a soft gradient with two light shapes (no text).
pub fn backdrop_svg(top: &str, bottom: &str, ink: &str) -> Vec<u8> {
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 160 90\" width=\"720\" height=\"405\">\
         <defs><linearGradient id=\"g\" x1=\"0\" y1=\"0\" x2=\"1\" y2=\"1\"><stop offset=\"0\" stop-color=\"{top}\"/>\
         <stop offset=\"1\" stop-color=\"{bottom}\"/></linearGradient></defs>\
         <rect width=\"160\" height=\"90\" fill=\"url(#g)\"/>\
         <circle cx=\"118\" cy=\"30\" r=\"26\" fill=\"{ink}\" opacity=\".22\"/>\
         <ellipse cx=\"40\" cy=\"92\" rx=\"70\" ry=\"24\" fill=\"{bottom}\" opacity=\".18\"/></svg>"
    )
    .into_bytes()
}

/// `(bytes, content type)` for a demo `/img/<kind>/<ident>`, or None.
pub fn poster(kind: &str, ident: &str) -> Option<(Vec<u8>, String)> {
    let art = kind.ends_with("-art");
    if kind.starts_with("series") {
        let &(_, title, _, top, bottom, ink, serif) = series(ident.parse::<u32>().ok()?)?;
        let svg = if art { backdrop_svg(top, bottom, ink) } else { poster_svg(title, top, bottom, ink, serif) };
        return Some((svg, "image/svg+xml".into()));
    }
    let rid = if kind.starts_with("plex") {
        PLEX_KEYS.iter().find(|(k, _)| *k == ident).map(|(_, r)| *r)
    } else {
        ident.parse::<u32>().ok()
    }?;
    let &(_, title, _, top, bottom, ink, serif) = movie(rid)?;
    let svg = if art { backdrop_svg(top, bottom, ink) } else { poster_svg(title, top, bottom, ink, serif) };
    Some((svg, "image/svg+xml".into()))
}

fn demo_movie(rid: u32, extra: Value) -> Value {
    let m = movie(rid).expect("demo movie");
    let mut d = json!({"title": m.1, "year": m.2, "radarr_id": rid, "poster": poster_url("movie", &rid.to_string())});
    if let (Value::Object(o), Value::Object(e)) = (&mut d, extra) {
        o.extend(e);
    }
    d
}

const H_DUNE: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
const H_PAST: &str = "b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2";
const H_ANAT: &str = "c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3";
const H_RATIO: &str = "d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4";
const H_LUPIN: &str = "e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5";

/// The four demo torrents (one a Sonarr season the H&R guard flags) through the real title-map, summarize and sort functions, plus one
/// of the ratio boost (marked like the status does).
pub fn demo_torrents() -> Vec<Value> {
    let raw = [
        json!({"hash": H_DUNE, "name": "Dune.Part.Two.2024.2160p.UHD.BluRay.x265-GROUP",
               "state": "uploading", "progress": 1, "ratio": 0.42, "seeding_time": 12 * 3600}),
        json!({"hash": H_PAST, "name": "Past.Lives.2023.2160p.WEB-DL.DDP5.1.HDR.H.265-GROUP",
               "state": "stalledUP", "progress": 1, "ratio": 1.37, "seeding_time": 30 * 3600}),
        json!({"hash": H_ANAT, "name": "Anatomy.of.a.Fall.2023.2160p.WEB.H265-GROUP",
               "state": "downloading", "progress": 0.62, "ratio": 0.0, "seeding_time": 0, "dlspeed": 18_400_000}),
        json!({"hash": H_LUPIN, "name": "Lupin.S01.2160p.NF.WEB-DL.DDP5.1.HDR.H.265-GROUP", "category": "sonarr",
               "state": "uploading", "progress": 1, "ratio": 0.08, "seeding_time": 19 * 3600}),
    ];
    let history = [json!({"downloadId": H_DUNE.to_uppercase(), "movieId": 2}),
                   json!({"downloadId": H_PAST.to_uppercase(), "movieId": 4})];
    let queue = [json!({"downloadId": H_ANAT.to_uppercase(), "movieId": 3})];
    let movies: Vec<Value> = MOVIES.iter().map(|m| json!({"id": m.0, "title": m.1})).collect();
    let titles = torrent_title_map(Some(&history), Some(&queue), Some(&movies));
    let mut list: Vec<Value> =
        raw.iter().map(|t| summarize_torrent(t, Some(&torrent_title(t, Some(&titles))), None)).collect();
    let ratio = json!({"hash": H_RATIO, "name": "Kyoufu.Collector.S01E07.1080p.WEB.H264-playWEB", "category": "ratio",
                       "state": "uploading", "progress": 1, "ratio": 0.8, "seeding_time": 17 * 3600,
                       "uploaded": 4_080_218_931i64, "size": 5_100_273_664i64});
    let mut r = summarize_torrent(&ratio, None, None);
    mark_ratio(&mut r, &ratio, 48.0);
    list.push(r);
    sort_torrents(&mut list);
    list
}

/// The demo's H&R guard deadline for Lupin S01: in 5 days and 7 hours, whole minutes.
pub fn demo_lupin_deadline(now: f64) -> i64 {
    (now as i64).div_euclid(60) * 60 + 5 * 86_400 + 7 * 3600
}

/// The demo title the guard flags (the after-seed shutdown fakes its wait on it).
pub const DEMO_AT_RISK: &str = "Lupin S01";
/// Hours Lupin S01 still needs in the demo (49 h − its 19 h).
pub const DEMO_NEED_HOURS: i64 = 30;

/// The guard's fields on the demo list: only Lupin S01 is at risk.
pub fn demo_hr(list: &mut [Value], now: f64) {
    for t in list.iter_mut() {
        let lupin = t.get("title").and_then(Value::as_str) == Some(DEMO_AT_RISK);
        let fields = if lupin {
            [
                ("hr_deadline", json!(demo_lupin_deadline(now))),
                ("hr_need_hours", json!(DEMO_NEED_HOURS)),
                ("hr_at_risk", json!(true)),
                ("hr_missed", json!(false)),
            ]
        } else {
            crate::logic::hr_guard::eval_fields(None)
        };
        if let Some(o) = t.as_object_mut() {
            for (k, v) in fields {
                o.insert(k.into(), v);
            }
        }
    }
}

/// `demo_status(app_name, power, settings)`; `played` = seconds into the
/// demo movie; `ratio_boost` = the ratio boost view (with its fixed demo event).
pub fn demo_status(app_name: &str, power: Value, settings: Value, played: i64, now: f64, ratio_boost: Value) -> Value {
    let mut torrents = demo_torrents();
    demo_hr(&mut torrents, now);
    let warnings = hr_warnings(&torrents);
    let risk = crate::logic::status::hr_risk(&torrents);
    json!({
        "app_name": app_name,
        "server_time": now,
        "dry_run": true,
        "demo": true,
        "pc": {"hostname": "DEMO-PC", "uptime": 3 * 86400 + 4 * 3600, "platform": "win32", "disks": [
            {"drive": "C:", "free_gb": 181.4, "total_gb": 930.5, "used_pct": 80.5},
            {"drive": "D:", "free_gb": 807.2, "total_gb": 931.5, "used_pct": 13.3},
        ]},
        "services": {"plex": true, "radarr": true, "prowlarr": true, "bazarr": true, "qbittorrent": true},
        "now_playing": [{
            "title": "Dune: Part Two", "year": 2024, "player": "Samsung TV, sufragerie",
            "product": "Plex for Samsung", "state": "playing", "state_ro": "rulează",
            "progress": crate::json::py_round(played as f64 / 9960.0 * 100.0, 1), "position": played, "duration": 9960,
            "decision": "direct_play", "decision_ro": "redare directă", "transcode": false,
            "rating_key": "101", "poster": poster_url("plex", "101"),
            "backdrop": poster_url("plex-art", "101"), "on_tv": true,
        }],
        "downloads": [demo_movie(3, json!({"percent": 62.0, "time_left": "8 min", "status": "Se descarcă", "movie_id": 3}))],
        "waiting": [
            demo_movie(3, json!({"status": "Se descarcă acum", "downloading": true})),
            demo_movie(5, json!({"status": "Așteaptă lansarea digitală (17 nov 2026)", "downloading": false})),
            demo_movie(6, json!({"status": "Se caută în 4K pe FileList", "downloading": false})),
        ],
        "library": [
            demo_movie(2, json!({"size_gb": 61.8, "ro_subs": true})),
            demo_movie(4, json!({"size_gb": 19.1, "ro_subs": false})),
            demo_movie(1, json!({"size_gb": 19.0, "ro_subs": true})),
        ],
        "torrents": torrents,
        "hr_warnings": warnings,
        "hr_risk": risk,
        "ratio_boost": ratio_boost,
        "power": power,
        "settings": settings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn svg_reference() {
        // The reference SVG for movie 2, byte for byte.
        let (svg, ct) = poster("movie", "2").unwrap();
        assert_eq!(ct, "image/svg+xml");
        let s = String::from_utf8(svg).unwrap();
        let want = "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 100 150\" width=\"240\" height=\"360\"><defs><linearGradient id=\"g\" x1=\"0\" y1=\"0\" x2=\"0\" y2=\"1\"><stop offset=\"0\" stop-color=\"#C9772E\"/><stop offset=\"1\" stop-color=\"#3B1D10\"/></linearGradient></defs><rect width=\"100\" height=\"150\" fill=\"url(#g)\"/><circle cx=\"50\" cy=\"56\" r=\"22\" fill=\"#FFF1DE\" opacity=\".14\"/><text x=\"50\" y=\"104.0\" text-anchor=\"middle\" font-family=\"Arial Black, Arial, sans-serif\" font-size=\"10.8\" font-weight=\"700\" letter-spacing=\"1\" fill=\"#FFF1DE\">DUNE: PART</text><text x=\"50\" y=\"116.0\" text-anchor=\"middle\" font-family=\"Arial Black, Arial, sans-serif\" font-size=\"10.8\" font-weight=\"700\" letter-spacing=\"1\" fill=\"#FFF1DE\">TWO</text></svg>";
        assert_eq!(s, want);
        assert!(s.contains(">TWO</text></svg>"));
        assert_eq!(poster("plex", "101").unwrap().0, poster("movie", "2").unwrap().0);
        assert!(String::from_utf8(poster("plex-art", "101").unwrap().0).unwrap().contains("viewBox=\"0 0 160 90\""));
        assert!(poster("plex", "2").is_none());
        assert!(poster("movie", "7").is_none());
        assert_eq!(lines("Anatomy of a Fall", 10), ["ANATOMY OF", "A FALL"]);
    }

    #[test]
    fn demo_torrents_shape() {
        let t = demo_torrents();
        let titles: Vec<&str> = t.iter().map(|x| x["title"].as_str().unwrap()).collect();
        assert_eq!(titles, ["Dune: Part Two", "Lupin S01", "Anatomy of a Fall", "Kyoufu.Collector.S01E07.1080p.WEB.H264-playWEB", "Past Lives"]);
        assert_eq!((t[3]["ratio_boost"].clone(), t[3]["hours_left"].clone()), (json!(true), json!(31)));
        assert_eq!(t[0]["remaining"], json!("mai are nevoie de 36 h sau ratio 1"));
        assert_eq!(hr_warnings(&t).len(), 2);
        let mut t = t;
        demo_hr(&mut t, 1_000_000.0);
        assert_eq!((t[1]["hr_at_risk"].clone(), t[1]["hr_need_hours"].clone()), (json!(true), json!(30)));
        assert_eq!(t[1]["hr_deadline"], json!(demo_lupin_deadline(1_000_000.0)));
        assert!(t.iter().filter(|x| x["hr_at_risk"] == json!(true)).count() == 1);
    }
}
