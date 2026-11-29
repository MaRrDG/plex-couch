//! Job-only calls to Radarr and Sonarr (both speak the same v3 API): import lists,
//! commands, queue, manual import, history by download id, series/episodes, release push.
//! Used by `jobs::watchlist`, `jobs::watchlist_alt`, `jobs::strip_dv`, `jobs::seed_keeper` and `jobs::library_cleanup`. Header `X-Api-Key`
//! (sent even when empty); the key is never logged.

use crate::services::{Client, UpResult, UpstreamError};
use reqwest::Method;
use serde_json::{json, Value};
use std::time::Duration;

/// Jobs are not latency-critical; manual import scans the download folder.
pub const ARR_TIMEOUT: Duration = Duration::from_secs(30);
pub const PAGE_SIZE: usize = 200;
pub const MAX_PAGES: usize = 100;

#[derive(Clone)]
pub struct Arr {
    pub c: Client,
    /// `radarr` or `sonarr`.
    pub name: &'static str,
}

/// A JSON array, or `[]` for an empty body; anything else is a body error.
fn as_array(v: Option<Value>) -> UpResult<Vec<Value>> {
    match v {
        None => Ok(Vec::new()),
        Some(Value::Array(a)) => Ok(a),
        Some(_) => Err(UpstreamError::Body),
    }
}

impl Arr {
    pub fn radarr(c: Client) -> Arr {
        Arr { c, name: "radarr" }
    }

    pub fn sonarr(c: Client) -> Arr {
        Arr { c, name: "sonarr" }
    }

    /// `Radarr` / `Sonarr` for log lines.
    pub fn label(&self) -> &'static str {
        if self.name == "radarr" {
            "Radarr"
        } else {
            "Sonarr"
        }
    }

    fn url(&self, path: &str) -> String {
        self.c.url(self.name, &format!("/api/v3{path}"))
    }

    pub async fn get(&self, path: &str) -> UpResult<Option<Value>> {
        let key = self.c.keys.get(self.name);
        self.c.http.get_json(&self.url(path), &[("X-Api-Key", &key)], ARR_TIMEOUT).await
    }

    async fn send(&self, method: Method, path: &str, body: Option<&Value>) -> UpResult<Option<Value>> {
        let key = self.c.keys.get(self.name);
        let mut h: Vec<(&str, &str)> = vec![("X-Api-Key", &key), ("Accept", "application/json")];
        let bytes = body.map(|b| serde_json::to_vec(b).unwrap_or_default());
        if bytes.is_some() {
            h.push(("Content-Type", "application/json"));
        }
        let r = self.c.http.request(method, &self.url(path), &h, bytes, ARR_TIMEOUT).await?;
        if r.body.is_empty() {
            return Ok(None);
        }
        Ok(serde_json::from_slice(&r.body).ok())
    }

    /// `GET /importlist`.
    pub async fn import_lists(&self) -> UpResult<Vec<Value>> {
        as_array(self.get("/importlist").await?)
    }

    /// `POST /command` with `body` (`{"name": ..., ...}`).
    pub async fn command(&self, body: &Value) -> UpResult<Option<Value>> {
        self.send(Method::POST, "/command", Some(body)).await
    }

    /// `GET /queue?pageSize=100` -> `.records` (first page; the watchlist auto-import).
    pub async fn queue(&self) -> UpResult<Vec<Value>> {
        let v = self.get("/queue?pageSize=100").await?;
        Ok(v.and_then(|v| v.get("records").and_then(Value::as_array).cloned()).unwrap_or_default())
    }

    /// Every record of a paged endpoint (`<path>&page=N&pageSize=200`) up to
    /// `totalRecords`. A page without `records`/`totalRecords`, an empty page before the
    /// total is reached, or more than [`MAX_PAGES`] pages is an error.
    pub async fn paged(&self, path_with_query: &str) -> UpResult<Vec<Value>> {
        let mut out = Vec::new();
        for page in 1..=MAX_PAGES {
            let v = self.get(&format!("{path_with_query}&page={page}&pageSize={PAGE_SIZE}")).await?.ok_or(UpstreamError::Body)?;
            let total = v.get("totalRecords").and_then(Value::as_u64).ok_or(UpstreamError::Body)? as usize;
            let recs = v.get("records").and_then(Value::as_array).ok_or(UpstreamError::Body)?;
            out.extend(recs.iter().cloned());
            if out.len() >= total {
                return Ok(out);
            }
            if recs.is_empty() {
                return Err(UpstreamError::Other("paging ended before totalRecords"));
            }
        }
        Err(UpstreamError::Other("too many pages"))
    }

    /// Every queue record (all pages).
    pub async fn queue_all(&self) -> UpResult<Vec<Value>> {
        self.paged("/queue?includeUnknownMovieItems=true&includeUnknownSeriesItems=true").await
    }

    /// Sonarr: every queue record with its episode and series (all pages).
    pub async fn queue_with_episodes(&self) -> UpResult<Vec<Value>> {
        self.paged("/queue?includeEpisode=true&includeSeries=true").await
    }

    /// `DELETE /queue/bulk?removeFromClient=true&blocklist=true&skipRedownload=true`
    /// `{"ids": [...]}`: drops the downloads from the client and blocklists the releases.
    pub async fn queue_remove_blocklist(&self, ids: &[i64]) -> UpResult<()> {
        let path = "/queue/bulk?removeFromClient=true&blocklist=true&skipRedownload=true";
        self.send(Method::DELETE, path, Some(&json!({"ids": ids}))).await?;
        Ok(())
    }

    /// `GET /manualimport?downloadId=..&<movieId|seriesId>=..&filterExistingFiles=false`.
    pub async fn manual_import(&self, download_id: &str, id_param: &str, id: i64) -> UpResult<Vec<Value>> {
        let dl = urlencode(download_id);
        as_array(self.get(&format!("/manualimport?downloadId={dl}&{id_param}={id}&filterExistingFiles=false")).await?)
    }

    /// The history records of one download: `GET /history?downloadId=<UPPER>` (the *arr
    /// apps store the hash upper-case), every page, then filtered client-side by
    /// `downloadId` (case-insensitive) in case the server ignores the filter.
    pub async fn history_for_download(&self, download_id: &str) -> UpResult<Vec<Value>> {
        let want = download_id.trim().to_ascii_uppercase();
        let recs = self.paged(&format!("/history?downloadId={}", urlencode(&want))).await?;
        Ok(recs
            .into_iter()
            .filter(|r| r.get("downloadId").and_then(Value::as_str).is_some_and(|d| d.trim().eq_ignore_ascii_case(&want)))
            .collect())
    }

    /// `GET /movie` (Radarr) or `GET /series` (Sonarr), uncached.
    pub async fn items(&self) -> UpResult<Vec<Value>> {
        let path = if self.name == "radarr" { "/movie" } else { "/series" };
        match self.get(path).await? {
            Some(Value::Array(a)) => Ok(a),
            _ => Err(UpstreamError::Body),
        }
    }

    /// Sonarr `GET /tag` -> the id of the tag with this label (case-insensitive).
    pub async fn tag_id(&self, label: &str) -> UpResult<Option<i64>> {
        let tags = as_array(self.get("/tag").await?)?;
        Ok(tags.iter().find(|t| t.get("label").and_then(Value::as_str).is_some_and(|l| l.eq_ignore_ascii_case(label))).and_then(|t| t.get("id").and_then(Value::as_i64)))
    }

    /// Sonarr `GET /series/<id>`.
    pub async fn series(&self, id: i64) -> UpResult<Value> {
        self.get(&format!("/series/{id}")).await?.ok_or(UpstreamError::Body)
    }

    /// Sonarr `PUT /series/<id>` with the full series object.
    pub async fn put_series(&self, id: i64, series: &Value) -> UpResult<Option<Value>> {
        self.send(Method::PUT, &format!("/series/{id}"), Some(series)).await
    }

    /// Sonarr `DELETE /series/<id>?deleteFiles=true&addImportListExclusion=false`.
    pub async fn delete_series(&self, id: i64) -> UpResult<()> {
        self.send(Method::DELETE, &format!("/series/{id}?deleteFiles=true&addImportListExclusion=false"), None).await?;
        Ok(())
    }

    /// Sonarr `GET /episode?seriesId=<id>`.
    pub async fn episodes(&self, series_id: i64) -> UpResult<Vec<Value>> {
        match self.get(&format!("/episode?seriesId={series_id}")).await? {
            Some(Value::Array(a)) => Ok(a),
            _ => Err(UpstreamError::Body),
        }
    }

    /// Sonarr `GET /episodefile?seriesId=<id>`.
    pub async fn episode_files(&self, series_id: i64) -> UpResult<Vec<Value>> {
        match self.get(&format!("/episodefile?seriesId={series_id}")).await? {
            Some(Value::Array(a)) => Ok(a),
            _ => Err(UpstreamError::Body),
        }
    }

    /// `GET /rootfolder` -> the root folder paths.
    pub async fn root_folders(&self) -> UpResult<Vec<String>> {
        let a = as_array(self.get("/rootfolder").await?)?;
        Ok(a.iter().filter_map(|r| r.get("path").and_then(Value::as_str).map(String::from)).collect())
    }

    /// Sonarr `GET /history/series?seriesId=<id>&eventType=<n>`: every record of one series
    /// (not paged). `3` is `downloadFolderImported` (`data.droppedPath` is the download copy).
    pub async fn series_history(&self, series_id: i64, event_type: i64) -> UpResult<Vec<Value>> {
        as_array(self.get(&format!("/history/series?seriesId={series_id}&eventType={event_type}")).await?)
    }

    /// Radarr `GET /movie/<id>` (with its `movieFile`).
    pub async fn movie(&self, id: i64) -> UpResult<Value> {
        self.get(&format!("/movie/{id}")).await?.ok_or(UpstreamError::Body)
    }

    /// Radarr `GET /history/movie?movieId=<id>&eventType=<n>`: every record of one movie
    /// (not paged). `3` is `downloadFolderImported` (`data.droppedPath` is the download copy).
    pub async fn movie_history(&self, movie_id: i64, event_type: i64) -> UpResult<Vec<Value>> {
        as_array(self.get(&format!("/history/movie?movieId={movie_id}&eventType={event_type}")).await?)
    }

    /// Radarr `POST /release/push` with one release: Radarr matches it to a movie, decides,
    /// and grabs it at once when `approved`. Returns the decisions (an array in current
    /// Radarr, a single object in older ones).
    pub async fn release_push(&self, release: &Value) -> UpResult<Vec<Value>> {
        match self.send(Method::POST, "/release/push", Some(release)).await? {
            Some(Value::Array(a)) => Ok(a),
            Some(v @ Value::Object(_)) => Ok(vec![v]),
            _ => Err(UpstreamError::Body),
        }
    }

    /// Sonarr `PUT /episode/monitor` `{"episodeIds": [...], "monitored": true}`.
    pub async fn monitor_episodes(&self, ids: &[i64]) -> UpResult<()> {
        self.set_episodes_monitored(ids, true).await
    }

    /// Sonarr `PUT /episode/monitor` `{"episodeIds": [...], "monitored": <monitored>}`.
    pub async fn set_episodes_monitored(&self, ids: &[i64], monitored: bool) -> UpResult<()> {
        self.send(Method::PUT, "/episode/monitor", Some(&json!({"episodeIds": ids, "monitored": monitored}))).await?;
        Ok(())
    }

    /// Sonarr `DELETE /episodefile/bulk` `{"episodeFileIds": [...]}`: deletes the files from
    /// disk (Sonarr's recycle bin setting applies).
    pub async fn delete_episode_files(&self, ids: &[i64]) -> UpResult<()> {
        self.send(Method::DELETE, "/episodefile/bulk", Some(&json!({"episodeFileIds": ids}))).await?;
        Ok(())
    }

    /// Radarr `DELETE /movie/<id>?deleteFiles=true&addImportListExclusion=true`: the movie,
    /// its folder, and an exclusion so no import list (the Plex Watchlist) adds it again.
    pub async fn delete_movie_excluded(&self, id: i64) -> UpResult<()> {
        self.send(Method::DELETE, &format!("/movie/{id}?deleteFiles=true&addImportListExclusion=true"), None).await?;
        Ok(())
    }

    /// Radarr `DELETE /movie/<id>?deleteFiles=true&addImportExclusion=false`: the movie and
    /// its folder, no exclusion (putting it back on the Watchlist adds it again).
    pub async fn delete_movie(&self, id: i64) -> UpResult<()> {
        self.send(Method::DELETE, &format!("/movie/{id}?deleteFiles=true&addImportExclusion=false"), None).await?;
        Ok(())
    }
}

/// Percent-encode a query value (RFC 3986 unreserved characters stay).
pub fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
