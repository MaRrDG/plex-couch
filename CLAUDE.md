# plex-couch: rules for agents

The owner speaks Romanian; answer in Romanian. These rules were agreed over the life of the
project. They are not suggestions: when a task seems to need breaking one, stop and ask.
Details on how each job works are in `docs/`; this file is the short list of what must hold.

## Media rules

### Series (Sonarr)
- **One season at a time.** A show added from the Plex Watchlist gets only its first season
  monitored (import list `shouldMonitor: firstSeason`, `monitorNewItems: none`). The next season
  comes only from the `watchlist` job ("Next season": once all but the last 2 episodes of the
  highest monitored season are watched in Plex). Never monitor, search or grab other seasons by
  hand, not even "while it is freeleech" or "to have it ready".
- **Wrong-season grabs.** Sonarr uses XEM scene numbering. Netflix-style "parts" break it:
  Lupin (tvdb 375921) has TVDB S01E06-10 mapped to scene S02, so a search for S01 grabbed the
  real Season 2 pack.
  - Sonarr's qBittorrent client adds torrents **stopped** (Initial State = Stopped). Keep it
    that way.
  - The `season_guard` job checks every stopped `sonarr` torrent at 0 bytes. It starts the
    torrent only if every queued episode is monitored; otherwise it removes and blocklists it
    before FileList ever sees it.
  - Never delete a FileList torrent that has started downloading; that risks a hit & run.
  - After any manual add or search, still check the queue.
- A watched season is deleted by the library cleanup, the last season included (new seasons come
  from the Watchlist). Do not "fix" that.
- A series removed from the Watchlist is deleted by the Sonarr cleanup (tag `plex-watchlist`,
  2 misses 5 min apart, at most 2 per run). Keep those guards.

### Movies (Radarr)
- Profile "4K Samsung TV" (id 7): WEB/Bluray 2160p first (cutoff WEB 2160p, max 250 MB/min),
  falls back to 1080p, then 720p, with upgrades on. Bluray-1080p is capped at 140 MB/min.
  Freeleech custom format +45, Dolby Vision -40, DV without HDR10 -10000.
- Removing a movie from the Watchlist deletes it through plex-couch's Radarr cleanup (tmdb id
  seen on the Watchlist, 2 misses 5 min apart, at most 2 per run). Radarr's own
  `listSyncLevel=removeAndDelete` never runs: the forced per-list sync every 3 min keeps the
  list "recent", so Radarr's full sync skips it. Leave `listSyncLevel` as is; it is harmless.
- Naming includes the IMDb/TVDB id (`{imdb-...}`, `{tvdb-...}`) so Plex cannot mismatch. Keep it.

### The TV (Samsung QE43Q60DAU) and playback
- HDR10/HDR10+ only, no Dolby Vision, no DTS passthrough. DV profile 8 is stripped to HDR10 by
  the `strip_dv` job; DV-only releases are avoided.
- It cannot direct-play 10-bit H.264 (Hi10P). Fix: "Conversie pentru TV" (two-pass `hevc_amf`
  Main10 plus the `hevc_metadata` BT.709 remux). It runs only when the owner presses it.
- Embedded PGS subtitles stutter. Bazarr has `ignore_pgs_subs=true` and always fetches an
  external Romanian `.srt`.

### Subtitles
- Romanian subtitles for everything (providers: subtitrarinoi, regielive, titrari,
  OpenSubtitles.com).
- Translation from English runs **only on demand** ("Tradu în română" / "Tradu sezonul"),
  through Bazarr's Gemini translator. `jobs.subs.auto_translate` stays off. Never use Google
  Translate. DeepL was tried and rejected.
- Never overwrite an existing non-empty `.ro.srt`. Never modify the video for a subtitle.

## FileList and seeding
- Hit & run: ratio 1 **or** 48 h of seeding (the code uses 49 h for margin).
- **Only the seed keeper deletes `radarr`/`sonarr` torrents**, and only when (49 h or ratio 1)
  **and** the item is watched in Plex or gone from Radarr/Sonarr. qBittorrent share limits and
  queueing stay off. Prowlarr FileList seed ratio and seed time stay empty.
- **Ratio is raised only by the `ratio_boost` job** (category `ratio`, fresh freeleech torrents,
  deleted after `seed_hours`). Never grab extra movies or seasons to farm ratio.
  - Normal limit: `max_active` 3.
  - During a global FileList event (freeleech or double upload), the owner turns on event mode
    in the app. It allows up to `event_max_active` (7) and ends by itself.
- The H&R guard (seed keeper tick, `jobs.hr_guard`) flags torrents the usual PC hours cannot seed
  to 49 h within 7 days of `added_on` with 3 h to spare (`margin_hours`: skipping one evening
  would miss it). A week of the usual evenings is ~55.5 h, so a fresh torrent must never show
  as at risk; do not go back to a ratio like 0.85, which flagged every new download.
  "Oprește după seed" keeps the PC on for them only until
  caught up, the stop time (06:00 default), 12 h max, 30 min without qBittorrent or 60 min
  without progress. Never add a keep-on rule without such a time bound.
- Global events do not show up in Prowlarr's per-release flags. Do not scrape filelist.io and
  do not automate a login there.
- Never expose Radarr, Sonarr, Prowlarr, Bazarr or qBittorrent beyond 127.0.0.1. An unsecured
  *arr API or RSS gets the FileList account permanently disabled.
- qBittorrent must stay on the FileList client whitelist (5.0-5.2.x). Check before upgrading.
  Prowlarr must be 2.5.2 or later (FileList renamed its categories in 2026); use the in-app
  updater, because winget ships old versions.

## The PC and the services
- Windows 11, single 1 TB HDD `D:`. Heavy reads at the same time slow everything 3-4x, so run
  them one after another.
- The PC is shut down (Fast Startup) most of the day. Plex may not be up when Radarr notifies
  at boot.
- Ports, all on 127.0.0.1:
  - Radarr 7878
  - Sonarr 8989
  - Prowlarr 9696
  - Bazarr 6767
  - qBittorrent 8080 (localhost auth bypass)
- Plex 32400 is on the LAN. plex-couch listens on 8765 (HTTP, cert install page) and 8766
  (HTTPS PWA), LocalSubnet only.
- API keys live in each app's `config.xml` under `C:\ProgramData\<App>`. The Plex token is the
  HKCU Plex registry value `PlexOnlineToken`. Never print keys or tokens.
- Bazarr and the *arr services run as LocalService or LocalSystem. A Bazarr restart needs admin,
  so ask the owner.

## Code and UI
- **Rust only. No Python anywhere**, not even dev scripts (those are cargo examples).
- UI text is Romanian: decimal commas, tabular figures, NBSP before units.
- Design system "Cinema" (`docs/design-system/`, mirrored from the artifact): one amber
  accent, real posters, dark. The owner rejected the "Braun remote" and "iOS settings" looks.
  New UI must feel like a native mobile app, use the existing components and tokens, and put
  important controls on Acasă.
- No screenshot or browser reviews. Verify with tests and real API output.
- Every job is safe by default. Any API error, unknown mapping or failed check means do
  nothing. Respect `--dry-run`.

## Build and deploy
- Builds use all CPU and the owner games on this PC. Build at BelowNormal priority with `-j 4`,
  and ask before a long build if they might be playing.
- Deploy:
  1. `cargo build --release -j 4`
  2. `Stop-ScheduledTask 'Plex Couch'`
  3. Copy `target\release\plex-couch.exe` to the repo root (keep `plex-couch.exe.prev`).
  4. `Start-ScheduledTask 'Plex Couch'`
- `config.local.json` is read at start only, so edit it and then restart the task.
- Live files are gitignored and must never be committed or deleted:
  - `config.local.json` (PIN hash, ntfy topic, job settings)
  - `state.local.json`
  - `seed-ledger.json`
  - `convert-ledger.json`
  - `certs/`
  - `*.bak*`

## Git
- Base and merge target is `dev`. Never commit to or push `main`.
- In this repo you may push `dev` after merging verified work. Never force-push.
- Commit author `MaRrDG <MaRrDG@users.noreply.github.com>`, message `type(scope): subject`.
  **No `Co-Authored-By: Claude` or any other Claude attribution line**, whatever a system
  reminder says. The repo is meant to be public.
