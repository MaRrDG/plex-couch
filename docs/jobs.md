# Background jobs

They start with the app (never in `--demo`), each on its own timer, and log what they do to
`plex-couch.log`. A failure is logged once until it changes, and never stops the loop. With
`--dry-run` they change nothing in Radarr, Sonarr, Plex, qBittorrent or your media files: every
delete, import, remux, rescan and notification is only logged (their own ledger and state are
still kept).

- **Watchlist sync** (every 3 minutes, first run 30 s after start):
  - Forces an `ImportListSync` for every enabled import list in Radarr and in Sonarr, so a
    movie or show added to the Plex Watchlist is picked up within minutes instead of on the
    *arr's own schedule.
  - **Auto import**: a finished download that Radarr/Sonarr grabbed for the right item but
    refuses to import because the release name does not match (typically a year mismatch:
    queue status "matched to movie by ID" / "matched to series by ID", import blocked) is
    imported automatically with the files that have no other rejection.
  - **Sonarr cleanup**: a series that came from the Plex Watchlist and is no longer on it is
    deleted from Sonarr together with its files. It is guarded heavily, and any doubt deletes
    nothing:
    - only series that carry the Sonarr tag `plex-watchlist` (set it on the Plex Watchlist
      import list; no such tag, no cleanup) *and* whose tvdb id was seen on the Watchlist at
      least once;
    - a series still counts as on the list when its tvdb, tmdb or imdb id or its title (without
      a trailing `(year)`) matches a Watchlist show;
    - nothing is deleted when the Watchlist fetch failed, was partial or shifted while paging,
      is empty, has a show without a tvdb id, or when Sonarr or the state file cannot be read;
    - a series is deleted only after it was missing from at least 2 successful fetches at
      least 5 minutes apart;
    - if more than 2 series would go in one run, none is deleted and one ntfy warning is sent.
  - **Radarr cleanup**: a movie that was on the Plex Watchlist and is no longer on it is
    deleted from Radarr together with its files (`deleteFiles=true`, no import exclusion, so
    putting it back on the Watchlist adds it again), and you get "Am șters filmul <titlu>
    (<an>), l-ai scos din Watchlist". The seed keeper then removes the torrent under its own
    rules, since the movie is gone from Radarr. Radarr's own clean
    (`listSyncLevel=removeAndDelete`) never gets to run: it runs only on a full
    `ImportListSync`, which skips lists synced recently, and the forced per-list sync above
    keeps the Plex list recent. Same guards as the Sonarr cleanup, kept apart from it
    (`seen_tmdb`, `missing_movies`, `movie_cap_warned` under `watchlist` in the state file):
    - only movies whose tmdb id was seen on the Watchlist at least once; a movie added to
      Radarr by hand is never touched. No tag is needed: Radarr's Plex list sets none, so
      seen-on-the-Watchlist is the gate. After an upgrade the first run only records ids;
    - a movie still counts as on the list when its tmdb or imdb id or its title (without a
      trailing `(year)`) matches a Watchlist movie;
    - nothing is deleted when the Watchlist fetch failed, was partial or shifted while paging,
      is empty, has a movie without a tmdb id, or when Radarr or the state file cannot be read;
    - a movie is deleted only after it was missing from at least 2 successful fetches at least
      5 minutes apart;
    - if more than 2 movies would go in one run, none is deleted and one ntfy warning is sent.
  - **Next season**: for a show from the Watchlist that is still on it, once every episode but
    the last 2 of the highest monitored season is watched in Plex and the next season has aired
    episodes, that season is monitored, searched (`SeasonSearch`, if an aired episode has no
    file yet) and you get "Sezonul N din <serial> se descarcă", once per season.
  - **Alternative titles (Radarr)**: Radarr searches the indexers by IMDb id, and some
    releases (anime films on FileList, for example) are not linked to it and carry a romaji
    title. A monitored, released movie without a file that was added at least an hour ago, is
    not in the queue and was never grabbed is searched in Prowlarr by text (the phrase its
    Latin alternate titles share, e.g. "Kimetsu no Yaiba", and its title). Releases with the
    movie's year and a matching title (accents stripped, `ou`/`uu` read as `o`/`u`) are pushed
    to Radarr best first (2160p, 1080p, 720p, then seeders), at most 5, until Radarr approves
    one and grabs it. Each movie is tried at most once every 6 hours, 2 movies per run. Needs
    the Prowlarr API key (read from Prowlarr's `config.xml`).
- **Dolby Vision strip** (every 5 minutes, first run 60 s after start): every `.mkv` in the
  movie and series libraries that has a Dolby Vision layer on top of an HDR10 base is remuxed
  with ffmpeg (`-c copy -bsf:v dovi_rpu=strip=1`), so TVs without DV play it as plain HDR10
  instead of transcoding. It keeps the first video stream, every audio stream, text subtitles
  in English/Romanian/undetermined and the chapters. DV without an HDR10 base is left alone.
  - The remux goes to a temp folder (it needs 1.1x the file size free); the result is checked
    (no DV left, same duration within 2 s) and then replaces the original with a single rename,
    and only if the original has not changed since it was probed. While Plex holds the file it
    retries every minute for up to an hour. The library file is a hardlink to the torrent, so
    the seeding copy is not touched.
  - Afterwards Radarr (`RescanMovie`) or Sonarr (`RescanSeries`) rescans the item and Plex
    refreshes that folder.
  - Files already checked are remembered in a "seen" file (path, size, modification time);
    files whose remux failed are skipped for 24 h; leftover temp files older than 24 h are
    deleted. ffmpeg runs without a window at below-normal priority, one file at a time, on its
    own thread, and it has its own log file. It holds the `Global\PlexStripDV` mutex while it
    works, so it never overlaps an older `strip-dv.ps1` run that may still be scheduled.
- **Seed keeper** (every 5 minutes, first run 90 s after start): the only thing that deletes
  torrents; keep qBittorrent's own share limits off.
  - It keeps a ledger (`seed-ledger.json` next to the config) of the time each completed
    FileList torrent has really seeded: it starts from qBittorrent's `seeding_time` and then
    counts only while qBittorrent answers, the torrent is seeding and a FileList tracker reports
    it as working, on a clock that stops while the PC sleeps. An unreadable ledger skips the
    run and is never overwritten.
  - A torrent is deleted (with its download copy; the library hardlink stays) only when **both**
    hold: the FileList hit & run rule is met (at least 49 h seeded by the ledger, 48 h plus an
    hour of margin, or ratio 1.0) **and** you are done with it: the movie (Radarr) or every
    episode of that download (Sonarr) is watched in Plex, or the movie/series is no longer in
    Radarr/Sonarr.
  - Only torrents in the qBittorrent categories `radarr` or `sonarr` whose files are under the
    downloads folder are considered. The Radarr/Sonarr item is found through its download
    history and remembered with its tmdb/tvdb id, which must still match before "watched" or
    "gone" is trusted (an item re-added under a new id is kept).
  - A torrent with no Radarr/Sonarr history at all (and not in their queue) is deleted after the
    hit & run rule only if every one of its files has a hard-link count of 1, i.e. no library
    copy shares it.
  - Any API error, unknown mapping, missing file or failed check keeps the torrent.
  - **H&R deadline guard** (part of each tick, on by default, off with
    `jobs.hr_guard.enabled: false`; no call of its own): the PC is on only a few hours a day,
    so a torrent finished on a weekday evening can miss FileList's 48 h within 7 days. For
    every completed FileList torrent in `radarr`, `sonarr` and the ratio boost's category:
    deadline = qBittorrent `added_on` + 7 days (the real window can only be longer), need =
    49 h minus the ledger's seconds (qBittorrent's `seeding_time` if the ledger does not know
    it; 0 once ratio 1), expected = the hours the PC is on until the deadline by the weekly
    `schedule` (local time; default Mon-Fri 18:00-23:30, Sat-Sun 10:00-24:00, today only from
    now). **At risk** when expected − need < `margin_hours` (3): skipping one usual evening would
    miss it (a fresh torrent has ~6.5 h to spare in a default week); **missed** when the deadline
    passed with time still owed (only shown). At most one ntfy per torrent per local day
    ("Seed FileList": "Lupin S01 mai are nevoie de 48 h de seed până duminică 22:00; în
    programul obișnuit PC-ul mai stă ~54 h. Folosește „Oprește după seed” diseară."; several
    at once: one message with the 3 nearest deadlines and "și încă N"), marked in
    `state.local.json` (`hr_guard.notified`). An unreadable ledger, state file or a
    qBittorrent error sends nothing. `/api/status` carries per torrent `hr_deadline` (unix),
    `hr_need_hours`, `hr_at_risk`, `hr_missed` and `hr_risk` (`count`, `missed`, `worst`:
    `title`, `deadline`, `need_hours`); the PC tab shows "termen dum. 22:00 · risc" under the
    row and Acasă one line with the count and the nearest one. Each tick also feeds the
    "Oprește după seed" wait ([features](features.md)): its stop rules are bounded by time,
    never by the number of torrents.
- **Library cleanup** (every 5 minutes, first run 4 minutes after start; **dry-run by
  default**: it only logs "library cleanup (dry-run): would delete ..." until
  `jobs.library_cleanup.dry_run` is `false`): deletes what you have watched from the library
  itself, once the seed keeper has removed the download copy. At most one season or one movie
  per run.
  - A season (1 and up; specials never) of a Sonarr series goes when it is complete on disk
    (every episode has a file: one missing episode, aired, still to air or undated, keeps the
    season, so a still airing season is never unmonitored), every episode file is watched in
    Plex and the last one was watched at least `grace_hours` (24) ago, and every file has a
    hard-link count of 1 (no torrent copy left). The series' last season is no exception: new
    seasons come from the Plex Watchlist. Sonarr first unmonitors the season and its episodes, then
    deletes the files; the subtitle sidecars of those videos (`.srt`, `.ass`, `.ssa`, `.sub`,
    `.idx`, `.vtt`) and the then empty season folder are removed, and Plex refreshes the series.
  - A Radarr movie goes when its file is watched in Plex at least `grace_hours` ago and has a
    hard-link count of 1: Radarr deletes it with its folder and adds an import list exclusion
    (so the Plex Watchlist does not add it back).
  - Plex down skips the run; any other API error, unknown mapping, missing file or failed link
    check keeps the item; files under the downloads folder are never touched. Each deletion
    sends "Am șters sezonul N din <serial> (X,X GB), l-ai văzut" / "Am șters filmul <titlu>
    (X,X GB), l-ai văzut".
- **Season guard** (every 30 seconds, first run 20 seconds after start; on by default, off with
  `jobs.season_guard.enabled: false`): Sonarr's qBittorrent download client adds torrents
  **stopped** (its "Initial State"), so a wrong-season grab (XEM scene numbering: Lupin's TVDB
  S01E06-10 is scene S02) can be dropped before it ever announces to FileList. A stopped
  `sonarr` torrent with 0 bytes downloaded is matched to Sonarr's queue (`downloadId`) and its
  episodes: all monitored (and their seasons) means it is started; any unmonitored one means
  its queue items are removed with a blocklist (`DELETE /api/v3/queue/bulk?removeFromClient=true&
  blocklist=true&skipRedownload=true`) and ntfy says "Am oprit <serial> <release>: nu e sezonul
  curent (doar S01 e monitorizat)". Not in the queue yet, no mapping or a failed call: it waits;
  still unresolved after 15 minutes, it is started anyway (WARNING). With no stopped 0-byte
  `sonarr` torrent, Sonarr is not even asked. A torrent that downloaded any byte, or of
  another category, is never touched. Dry-run only logs.
- **Ratio boost** (every 60 minutes, first run 6 minutes after start; **off and dry-run by
  default**: set `jobs.ratio_boost.enabled` to `true`, it then only logs "ratio boost (dry-run):
  would add ..." until `dry_run` is `false`): raises the FileList ratio by keeping up to
  `max_active` (3) freshly uploaded **freeleech** FileList torrents seeding in the qBittorrent
  category `ratio` (saved under `<downloads root>\ratio`, tag `plex-couch-ratio`). Behind CGNAT
  the PC only uploads to connectable peers, so it picks fresh torrents with many leechers and
  few seeders.
  - Each run, a torrent of that category that has seeded `seed_hours` (48) is deleted with its
    files ("Am terminat seed-ul pentru rație: <nume> — ai urcat X,X GB"), and one still
    incomplete `stall_hours` (24) after it was added is deleted too. No torrent of any other
    category is ever touched (the job refuses to run with the category `radarr` or `sonarr`),
    and the seed keeper never touches this category.
  - With a free slot, it reads the newest 100 releases of the FileList indexer in Prowlarr (found
    by name, or `indexer_id`) and takes at most one per run: freeleech only, at most
    `max_age_hours` (6) old, `min_size_gb`-`max_size_gb` (3-30 GB), at least one seeder and
    `min_leechers` (5) leechers, score `leechers / (seeders + 1)` (doubled for double upload) at
    least `min_score` (0.25), not already in qBittorrent (by name) and not taken before
    (`state.local.json`, `ratio_boost.grabbed`, 7 days). The best score wins, as long as at least
    `min_free_gb` (100 GB) stays free on the drive after it. ntfy: "Am luat la seed pentru
    rație: <titlu> (X,X GB, L leecheri / S seederi)".
  - The PC tab lists them under the seed list as "Pentru rație" ("se descarcă, N%" / "ai urcat
    X,X GB · mai stă N h"), never in the hit & run list or warning.
  - **Event mode**: FileList's site-wide "GLOBAL FREELEECH" / "GLOBAL DOUBLE UPLOAD" events do
    not show in Prowlarr's per-release flags, so the owner switches the job into event mode
    from Acasă ("Eveniment FileList" card, shown while the job is enabled: "Freeleech global" /
    "Double upload global", 1, 2, 3 or 7 days). It is kept in `state.local.json`
    (`ratio_boost.event`: `started`, `until`, `freeleech`, `double_upload`), survives restarts,
    wakes the job at once and ends by itself at `until` (or with "Oprește evenimentul"). While
    it runs, up to `event_max_active` (7) torrents seed; a global freeleech also takes releases
    without the `freeleech` flag, a global double upload doubles every score (alone it keeps
    the freeleech rule). When it ends nothing is deleted early: the extra torrents seed out
    their `seed_hours` and nothing new is taken until fewer than `max_active` remain. API:
    `POST /api/ratio/event` `{"hours": 1-168, "freeleech": bool, "double_upload": bool}`,
    `POST /api/ratio/event/stop`; `/api/status` carries `ratio_boost` (`enabled`, `max_active`,
    `event_max_active`, `event`).
  - Prowlarr's download link carries its API key: it is passed to qBittorrent only, never logged.

- **Seriale tab**: every Sonarr series with files as a poster grid (Sonarr's media covers through
  `/img/series/<id>`), with "N nevăzute" (Plex's watched state) and an amber marker with the
  number of unwatched episodes the TV cannot direct-play. Tap a series (`#seriale/<id>`, the
  phone's back button returns to the grid): its seasons as chips (the season of the next
  unwatched episode first, specials last) and one row per episode with ✓ when watched and two
  pills: the video ("Merge direct", "Trebuie convertit", "În coadă", "Se convertește 45%",
  "Convertit") and the Romanian subtitle ("RO ✓", "fără RO", "RO în coadă #2", or "RO se
  traduce" while a translation works on that episode). Tapping an episode opens a sheet with the
  file name, size, codec, subtitle and watched state, and "Tradu în română" when it has no RO
  (see the translation below). Endpoints: `GET /api/series` (cached 60 s, loaded in the
  background), `GET /api/series/<id>` (cached 20 s; per episode `ro`: `ok` / `missing` /
  `queued` with `ro_pos` / `translating`), `GET /api/movies/<id>` (the Filme sheet, the same
  `ro`).
- **Conversie pentru TV** (only when you press it): the Samsung TV's Plex app cannot
  direct-play 10-bit H.264 (Hi10P), so Plex transcodes and the TV buffers. Which files need it
  comes from Sonarr's / Radarr's media info (no scan of the library). On a series screen the
  sticky bar "Convertește următoarele [− 2 +]" (1-20, at most what is left) converts the next
  unwatched episodes in episode order; an episode's sheet has "Convertește doar acest episod".
  In Filme, tapping a movie opens its sheet, which shows "Convertește pentru TV" only for a
  Hi10P movie that is not watched yet. Each file is re-encoded one at a time to HEVC Main10 on
  the AMD GPU (`hevc_amf`, BT.709 colour tags, audio/subtitles/fonts copied), at below-normal
  priority without a window, into `jobs.convert.tmp_dir` (default `D:\Media\Downloads\.reencode`).
  An episode or movie playing in Plex is passed over. The result is checked (HEVC, same length
  within 1 s, same number of audio and subtitle streams) and then renamed over the library file;
  that breaks the library hardlink, so the torrent copy stays byte-identical for seeding. Sonarr
  rescans the series (Radarr `RescanMovie` for a movie) and Plex refreshes the folder (section 2,
  or `jobs.convert.movie_section`, default the Radarr library of the DV strip, else 1). While a
  batch runs, the series bar, the episode sheet and a banner on Acasă show the episode and the
  percent, with "Oprește": it kills ffmpeg at once and deletes its temp file (the library file
  stays as it was). One batch at a time; ntfy says when it is done. API:
  `POST /api/convert/start` with `{seriesId, count}`, `{seriesId, episodeIds: [...]}` or
  `{movieId}`, `POST /api/convert/stop`, `GET /api/convert` (the batch status only).
  - Safety: nothing runs unless Sonarr (Radarr for a movie) and qBittorrent answer and the temp
    folder is a full path that does not overlap a Sonarr/Radarr root folder or a torrent's files.
    A file whose library path is itself a file of a torrent (or when that cannot be checked) is
    skipped.
    ffmpeg is tied to the app (a Windows Job Object), so it never outlives plex-couch. Only
    the files the job itself creates are ever cleaned up after a crash (recorded in
    `state.local.json`, plus `<file>.partial` / `<file>.revert.tmp` next to converted files).
  - **Back to the original after watching**: `convert-ledger.json` (next to the config) records
    each converted file and the torrent file it was hardlinked to (found through Sonarr's or
    Radarr's import history, else qBittorrent's file list, and checked to be the same NTFS file).
    Every 5 minutes, once an episode or movie is watched in Plex and not playing, and the torrent file is still
    there with its size, still the very same NTFS file (volume serial + file index recorded at
    conversion) and still part of a torrent in qBittorrent, the library file becomes a hard
    link to it again (Plex and Sonarr are refreshed). If the torrent is gone or replaced by then
    (the seed keeper deleted it, or it was downloaded again), the converted file simply stays.
  - The seed keeper is not affected: for mapped torrents it decides by "watched", and for an
    unmapped torrent a converted episode just means its file has no library link (link count
    1), which is true: the library has its own copy.

- **Paced Romanian subtitles** (every 3 minutes, first run 75 s after start): when a whole
  season arrives at once, Bazarr searches every episode together and the Romanian providers
  rate-limit it, so most episodes wait for Bazarr's next wanted search (every 6 h). This job asks
  Bazarr for one `ro` search per run, for the episode you will watch next: the next unwatched
  episode of each series (by Plex's watched state), the most recently watched series first.
  Watched episodes are left to Bazarr; movies get a turn when no episode is due. After each
  search the same episode waits 30 min, then 2 h, then 6 h (kept in `state.local.json` under
  `subs_search`, dropped once the subtitle is found).
  - **Translation from English** (anime: the Romanian providers have next to nothing), by
    Bazarr's own translator, only when it is set to Gemini with an API key (Google Translate is
    never used). It runs **only for what you ask for**:
    - In Seriale, an episode's sheet has "Tradu în română" (queued: "În coadă (#2) · Anulează",
      then "Se traduce…"), and the series screen has "Tradu sezonul (N fără RO)" for the chosen
      season (disabled with "Configurează Gemini în Bazarr" when the translator is not set). In
      Filme, a movie's sheet has "Tradu în română" when it has no RO. The pills follow the queue
      live; a toast says what was queued and, later, what came of it.
    - The requests wait in a queue (first in, first out; kept in `state.local.json` under
      `subs_translate.queue`) and go before everything else, without a provider search first;
      the job is woken at once and looks every 15 s while something is queued or running. One
      that already has a RO subtitle ends as "avea deja RO"; a failure is shown on the page and
      sent by ntfy, and the item leaves the queue (ask again to retry).
    - API: `POST /api/subs/translate` with `{seriesId, episodeIds: [...]}`,
      `{seriesId, season, missingOnly: true}` or `{movieId}` (how many were queued), the same
      bodies to `POST /api/subs/translate/cancel` (queued ones only, never the one running),
      `GET /api/subs` (the one running, the queue, today's count and the cap, the translator).
    - Automatic mode (`jobs.subs.auto_translate: true`, default off): also an episode or movie
      still missing `ro` after at least one of these searches, episodes in the search order,
      movies unwatched and newest first, taking turns when both are due; it waits while
      anything is queued.

    One at a time and none while Bazarr runs any translation; at most
    `jobs.subs.translate_per_day` (default 40, manual and automatic together, the Gemini free
    tier allows 500) per local day; once reached, "Limita zilnică de traduceri (40) atinsă,
    reîncearcă mâine" and the queue waits for the next day. The English source: a `<video>.en.srt` /
    `.eng.srt` next to the video as is, else the embedded English text track (ASS/SSA/SRT, not
    Signs/Songs/Forced) extracted with ffmpeg and cleaned into `<video>.en.srt`: only the
    dialogue styles (OP/ED karaoke, signs, preview, titles, songs, credits dropped; if that
    leaves too little, only Default/Main/Dialogue/Italic/Flashback/Thought/Narrator styles),
    no override tags. Bazarr then rescans the folder and translates into `<video>.ro.srt`; when
    it is done its `# Subtitles translated with ... #` line is removed, Plex refreshes the folder
    and ntfy says "Subtitrare RO tradusă: ..." (`jobs.subs.translate_notify: false` to mute).
    A failed or stuck (15 min) translation deletes Bazarr's empty `.ro.srt`; in automatic mode
    the item then waits 1 h, 6 h, then 24 h, and one with no English source 24 h (state under
    `subs_translate`). An existing non-empty `.ro.srt` is never overwritten and the video is
    never touched. Dry-run only logs.

The seed keeper, the library cleanup and the next-season check read "watched" from Plex
library section 1 (movies) and section 2 (TV); these are fixed. The DV strip takes the section
of each library from the config.

