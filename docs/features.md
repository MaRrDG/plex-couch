# Features

Four tabs: **Acasă** (what is on the TV and the four controls), **Filme** (library and what
comes next, as a poster grid), **Seriale** (the series library, episodes, RO subtitles and the
TV conversion) and **PC** (seeding, disk, services, notifications, shut down).

- **Now playing on the TV** (Plex sessions): poster, title, device, progress, Direct Play /
  Direct Stream / Transcode.
- **Monitors**: turn the PC displays off or on with one tap.
- **Auto monitors off**: when a new Plex session starts playing on another device (e.g. the
  TV), the PC monitors are turned off once. Moving the mouse turns them back on and they stay
  on for the rest of that session.
- **Downloads**: Radarr queue with progress and time left.
- **FileList seeding**: every FileList torrent in qBittorrent, shown by movie title (matched
  through Radarr's grab history and queue, else parsed from the release name), with a progress
  bar towards the hit & run rule (ratio 1.0 or 48 h of seeding) and "gata" once safe, or
  "gata, aștept să-l vezi" while the seed keeper ([jobs](jobs.md)) waits for you to watch it. The seeded
  time comes from the seed keeper's own ledger once it knows the torrent. A torrent the PC's usual
  hours will not seed to 48 h within FileList's 7 days (the H&R deadline guard, see
  [jobs](jobs.md)) gets "termen dum. 22:00 · risc" under its row, Acasă shows one line with how
  many are at risk and the nearest deadline, and ntfy says so once a day.
- **Waiting list** ("Urmează"): monitored Radarr movies without a file, with a human status
  (e.g. waiting for the digital release on a given date) or the download progress.
- **Library**: Radarr movies as posters with size and whether a Romanian subtitle exists (Bazarr).
- **Posters and backdrop**: proxied from Radarr's local media covers and Plex's photo transcoder
  through `/img/movie/<id>`, `/img/plex/<id>` and, for the blurred backdrop behind the
  now-playing card, `/img/plex-art/<id>` (falling back to Radarr's fanart, `/img/movie-art/<id>`);
  series posters and the series header art from Sonarr, `/img/series/<id>` and `/img/series-art/<id>`.
  Login required, digits-only ids, the API key and token stay on the PC. A drawn placeholder with
  the title is shown when there is no poster.
- **Disk space** and uptime.
- **Power**: shut down or restart after a 60 s countdown (then `shutdown /s /hybrid /t 0` or
  `/r /t 0`: the same as Start > Shut down, with Fast Startup and no forced close of unsaved
  apps), confirmed from an action sheet that warns about torrents still owing seed time, then a
  countdown banner with a cancel button.
- **Shut down after the movie**: from the same sheet, while something plays on the TV. When that
  Plex session ends at 90% or later (the credits), the normal 60 s countdown starts and a phone
  notification says so; stop the movie earlier and the PC stays on (it stays armed for the next
  session, for up to 3 h with nothing playing). A banner on every tab cancels it. This is kept in
  memory only: restarting Plex Couch disarms it.
- **Shut down after seed** ("Oprește după seed"): from the same sheet, only while the H&R
  deadline guard ([jobs](jobs.md)) flags a torrent, with the latest stop time as chips "06:00"
  (default), "08:00", "10:00". Arming turns the monitors off at once and keeps the PC on (it
  resets Windows' idle sleep timer on every Plex poll) only until the first of:
  - every torrent at risk at arm time is fine, counting only the scheduled windows still to
    come (tonight's is over once the PC is off), or reached ratio 1 / 49 h, was deleted, or
    missed its deadline;
  - the chosen stop time;
  - 12 h after arming (`jobs.hr_guard.cap_hours` can only lower it);
  - no successful seed keeper tick for 30 min (qBittorrent down), or no tracked torrent gained
    seeding time for 60 min (tracker or network down).

  None of these grows with the number of torrents. Then the normal 60 s countdown and an ntfy
  with the reason ("Seed-ul e la zi pentru Lupin S01, opresc PC-ul în 60 de secunde." / "Ora
  06:00, opresc PC-ul în 60 de secunde (Lupin S01 mai are nevoie de 6 h)."). A banner on every
  tab ("Se oprește după seed · cel târziu 06:00 · Lupin S01: mai are 6 h") has "Anulează" (no
  notification); a Plex session that starts playing disarms it too. Memory only like "after the
  movie", and arming one disarms the other. With `--dry-run` the countdown only logs "would
  run shutdown". API: `POST /api/power/after-seed` `{"until": "06:00"}` (default
  `jobs.hr_guard.stop`), `POST /api/power/after-seed/cancel`; `/api/status` `power.after_seed`
  (`until`, `stop_at`, `since`, `count`, the 3 nearest `torrents`). In demo, arming only fakes
  the state.
- **Phone notifications** through [ntfy](https://ntfy.sh) (optional): "Film gata" when a new
  movie is downloaded (as soon as Bazarr has the Romanian subtitle, or after 20 minutes without
  it), "Spațiu puțin" when the Radarr drive drops below 60 GB free, the after-movie and after-seed shutdowns,
  "Seed FileList" when a torrent may miss the H&R deadline (once a day),
  "Sezon nou" when the next season of a show starts downloading, and a "Watchlist" warning
  when the Sonarr cleanup stops itself because too many shows vanished at once (see [Background jobs](jobs.md)).
- **Service status** for Plex, Radarr, Prowlarr, Bazarr and qBittorrent. Every service is
  optional; a service that is down only blanks its own section.
- "Cinema" dark UI built from a small design system (`docs/design-system/`): one accent (Plex
  amber), real posters, self-hosted Figtree font, no external CDNs.
- **Installable PWA over HTTPS** (Android Chrome): a local, name-constrained certificate
  authority, a service worker that caches the app shell and the posters already seen, and an
  **offline view**: when the PC is off or the phone is away from home, the app opens on the
  last data it saw (every tab, series and movie sheets included) under the banner "PC-ul e
  oprit sau nu ești acasă · date de la 23:10" ("de ieri, 23:10", "din 28 nov., 23:10"),
  with every command disabled; it retries on its own (5 s, backing off to 1 min, at once when
  the app comes back to the front or the network returns) and the banner goes when the PC
  answers. The saved data shows at once on start, so a far-away PC never means a blank
  screen; with nothing saved yet it stays "PC-ul nu răspunde". Swipe left / right to change
  tabs. Without certificates the app only serves an error page, unless you start it with
  `--allow-http`.
- **Tray icon** on the PC: a click opens the app in the browser, the right-click menu stops it
  (see [Tray icon](setup.md#tray-icon)).

