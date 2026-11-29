# Setup

## Requirements

- Windows 10/11 (monitor and power control use Win32 APIs and `shutdown.exe`).
- To build: [Rust](https://rustup.rs) stable with the `x86_64-pc-windows-msvc` toolchain and the
  Visual Studio Build Tools ("Desktop development with C++", for the MSVC linker). No other
  runtime is needed: the exe is self-contained and does not need openssl.
- Optional, all on the same PC: Plex Media Server, Radarr (v3 API), Sonarr v4 (v3 API, for the
  watchlist jobs), Bazarr, Prowlarr, qBittorrent (Web UI enabled, with "Bypass authentication for
  clients on localhost" or credentials in the config).
- For the Dolby Vision strip: ffmpeg, e.g. `winget install Gyan.FFmpeg` (found automatically in
  the WinGet packages folder, or set `jobs.strip_dv.ffmpeg_bin`). Without it the job logs once
  and does nothing.
- For the watchlist jobs: a Plex token (read from the registry, see below) and the Plex
  Watchlist import list in Radarr and Sonarr.

API keys are read at runtime from the services' own config files (Radarr, Sonarr and Prowlarr
`config.xml`, Bazarr `config.yaml`) and the Plex token from the registry; they are never stored,
logged or returned. Paths, URLs and the tracker regex can be overridden in the config
(see `config.example.json`).

## Build

```
cargo build --release
```

Copy `target\release\plex-couch.exe` to the folder where it will run, for example the repo root
next to `config.local.json`. The exe looks for `config.local.json` and writes `plex-couch.log`
in its own folder, and `make-certs` writes `certs\` there by default, so keep them together.
Stop the running copy before you replace the exe.

## Setup

1. Copy `config.example.json` to `config.local.json` next to `plex-couch.exe` (optional —
   defaults are used for anything missing) and adjust URLs/paths if yours differ.
2. Set the PIN, 4 to 6 digits (stored only as a PBKDF2-SHA256 hash; 6-digit PINs auto-submit
   on the keypad):

   ```
   .\plex-couch.exe --set-pin 123456
   ```

3. Try it without touching the monitors, power or your files:

   ```
   .\plex-couch.exe --dry-run --allow-http
   ```

   Then open `http://<pc-lan-ip>:8765` on your phone. This already works in the browser, but
   only with `--allow-http`: without certificates the app otherwise serves just an error page.
   Set up HTTPS (next section) before you use it for real, then drop `--allow-http`.

   The release exe has no console window. Started from a terminal it prints to it, but the
   shell does not wait for it; stop it with *Ieșire* in its tray icon's menu, or run a debug
   build in the foreground with `cargo run -- --dry-run --allow-http` (Ctrl+C stops it).

4. **Run at logon** with Task Scheduler so it lives in your interactive session (required for
   the monitor controls):
   - Trigger: *At log on* of your user.
   - Action: *Start a program*, program `D:\path\to\plex-couch\plex-couch.exe`, arguments
     `--host 0.0.0.0 --port 8765 --config D:\path\to\plex-couch\config.local.json`.
   - Run only when the user is logged on; do not use "Run whether user is logged on or not".
   - Settings: untick "Stop the task if it runs longer than".

5. **Firewall**: allow inbound TCP 8765 (and 8766 for HTTPS) for the *Private* profile only,
   restricted to your LAN, for example (elevated PowerShell):

   ```
   New-NetFirewallRule -DisplayName "plex-couch" -Direction Inbound -Protocol TCP -LocalPort 8765,8766 `
     -Profile Private -RemoteAddress LocalSubnet -Action Allow
   ```

### Tray icon

While it runs, Plex Couch shows its icon in the notification area of the taskbar, with the
`app_name` as tooltip.

- **Click** (or double-click) opens the app in the default browser at
  `https://<pc-lan-ip>:8766/`: the IP the server certificate was made for (if the PC still has
  it), else the PC's private LAN IPv4, else `127.0.0.1`; with the HTTPS port from the command
  line or config. Without certificates it opens `http://<pc-lan-ip>:8765/` instead. With a
  specific `--host` that address is used.
- **Right-click** shows a menu with *Deschide Plex Couch* (the same as a click; the name follows
  `app_name`) and *Ieșire*,
  which stops the server cleanly, like Ctrl+C, and removes the icon. To start it again, run the
  scheduled task (or log off and on).
- If Explorer restarts, the icon comes back by itself; if the taskbar is not up yet at logon,
  the icon is added as soon as it is.
- `--no-tray` starts without the icon.

The log says which address a click opens (`tray: a click opens https://...`) at startup.

### Configuration

Everything is optional; missing keys use the defaults shown in `config.example.json`. Objects
merge with the defaults key by key, lists replace them. Relative `https` paths are resolved
against the config file's folder; give the `jobs` paths in full. The app writes `pin_hash`, `secret`, `session_epoch` and
`notifications.topic` itself.

| Key | What it does |
| --- | --- |
| `app_name` | Display name (page title, header, PWA manifest). |
| `settings.auto_monitors_off` | Turn the monitors off when a session starts on the TV (also a switch in the UI). |
| `filelist_tracker_regex` | Tracker URLs that count as FileList (case-insensitive). |
| `disks` | Drive letters shown on the PC tab. |
| `plex_poll_seconds` | How often Plex sessions are polled for the monitor and after-movie rules (at least 3). |
| `allowed_hosts` | Extra `Host` names to accept, e.g. `["plexpc.lan"]` (see Security). |
| `notifications` | `server`, `topic`, `disk_min_gb`, `ready_wait_minutes` (see ntfy below). |
| `https` | `port`, `cert`, `key`, `ca_cert`. |
| `services.<name>.url` | Base URL of `plex`, `radarr`, `sonarr`, `bazarr`, `prowlarr`, `qbittorrent`. |
| `services.plex.token` | Plex token; empty = read `token_registry_value` under `HKCU\<token_registry_key>`. |
| `services.radarr` / `sonarr` / `prowlarr` `.api_key` | API key; empty = read `<ApiKey>` from `config_xml`. |
| `services.bazarr.api_key` | API key; empty = read it from `config_yaml`. |
| `services.qbittorrent` | `username` / `password`, empty when localhost needs no login. |
| `jobs.watchlist.discover_url` | Where the Plex Watchlist is read (default `https://discover.provider.plex.tv`). |
| `jobs.strip_dv.libraries` | `[{"path": ..., "arr": "radarr"/"sonarr", "section": <Plex section>}]` to scan. |
| `jobs.strip_dv.ffmpeg_bin` | Folder with `ffmpeg.exe` and `ffprobe.exe`; empty = newest `Gyan.FFmpeg*\ffmpeg-*\bin` in `ffmpeg_packages`. |
| `jobs.strip_dv.ffmpeg_packages` | The WinGet packages folder to search (set it if winget installs elsewhere for you). |
| `jobs.strip_dv.tmp_dir` | Where remuxes are written before they replace the original. |
| `jobs.strip_dv.log`, `.seen` | The job's own log file and its list of files already checked. |
| `jobs.seed_keeper.downloads_root` | Only torrents under this folder can be deleted. |
| `jobs.library_cleanup.enabled` | Run the library cleanup at all (default `true`). |
| `jobs.library_cleanup.dry_run` | Only log what the library cleanup would delete (default `true`; the global dry-run also applies). |
| `jobs.library_cleanup.grace_hours` | Hours since the last watch before a season or movie may be deleted (default `24`). |
| `jobs.ratio_boost.enabled` / `.dry_run` | Run the ratio boost at all (default `false`) / only log what it would add or delete (default `true`; the global dry-run also applies). |
| `jobs.ratio_boost.max_active`, `.seed_hours`, `.stall_hours` | Torrents seeding at once (`3`), hours each seeds after completing (`48`), hours before an incomplete one is dropped (`24`). |
| `jobs.ratio_boost.event_max_active` | Torrents seeding at once while a FileList event set from Acasă runs (`7`, never fewer than `max_active`). |
| `jobs.ratio_boost.min_size_gb`, `.max_size_gb`, `.max_age_hours`, `.min_leechers`, `.min_score` | The release filter (`3`, `30`, `6`, `5`, `0.25`; score = leechers / (seeders + 1), doubled for double upload). |
| `jobs.ratio_boost.min_free_gb` | GB that must stay free on the save path's drive after a download (`100`). |
| `jobs.ratio_boost.category`, `.save_path`, `.indexer_id` | qBittorrent category (`ratio`; never `radarr`/`sonarr`), its folder (empty = `<downloads_root>\<category>`), the Prowlarr indexer id (empty = the one named FileList). |
| `jobs.subs.auto_translate` | Also translate missing RO subtitles on its own, after a provider search (default `false`; manual requests from Seriale / Filme work either way). The old key `jobs.subs.translate` is read as its alias when `auto_translate` is missing. |
| `jobs.subs.translate_per_day` | Translations started per local day at most, manual and automatic together (default `40`). |
| `jobs.subs.translate_notify` | ntfy when a translation is done or a manual one fails (default `true`). |
| `jobs.subs.movie_section` | Plex movies section refreshed after a movie translation (default: the DV strip's Radarr library, else `1`). |

The `jobs` defaults are the paths of the original setup (`D:\Media\Movies`, `D:\Media\Seriale`,
`D:\Media\Downloads`, ...); set them to yours.

### Phone notifications (ntfy)

Plex Couch can push notifications to your phone through [ntfy](https://ntfy.sh), a free
publish/subscribe service with an Android and iOS app. Nothing to sign up for: notifications go
to a *topic*, and anyone who subscribes to that topic name gets them.

1. Create a topic (a long random name; re-running keeps it, `--new-topic` replaces it):

   ```
   .\plex-couch.exe --setup-ntfy
   ```

   It prints the topic and its subscribe link. Restart Plex Couch afterwards.
2. Install the ntfy app on the phone and subscribe to that topic (the PC tab has the name and a
   "Copiază numele" button), then tap "Trimite un test" on the PC tab.

What you get: "Film gata" when Radarr finishes a new movie (right away once Bazarr has the
Romanian subtitle, otherwise after `ready_wait_minutes`), "Spațiu puțin" once when the drive of
Radarr's root folder drops below `disk_min_gb` free (again only after it has gone back above
`disk_min_gb + 10`), "Oprire după film", "Sezon nou" from the next-season job and the
"Watchlist" warning from the Sonarr cleanup, "Bibliotecă" when the library cleanup
deletes a watched season or movie, and "Rație" when the ratio boost takes or drops a torrent. Movies already in the library when notifications
are first turned on never notify. What was already sent is remembered in `state.local.json` next
to the config (git-ignored), so a restart does not repeat anything. The `notifications` block in
the config sets `server` (for a self-hosted ntfy), `disk_min_gb` and `ready_wait_minutes`.

The topic name works like a password for reading the notifications (movie titles and free disk
space): keep it private. It is stored only in the config file, shown only to logged-in clients
and never logged. With `--dry-run` notifications are only logged, unless `server` points to this
PC (127.0.0.1/localhost, for testing with a local server).

### HTTPS and installing the app on Android

Chrome only installs web apps and runs service workers on HTTPS. `plex-couch make-certs`
creates your own local certificate authority (CA) and a server certificate signed by it; the
phone trusts the CA once and then the app is a normal installable PWA.

1. Create the certificates. Use the PC's LAN IP; a fixed IP or a DHCP reservation on the router
   is recommended:

   ```
   .\plex-couch.exe make-certs --ip 192.168.1.50 --ip 127.0.0.1 --dns localhost
   ```

   This writes `certs\ca.key`, `certs\ca.pem`, `certs\ca.crt` (DER, for the phone),
   `certs\server.key` and `certs\server.pem` next to the exe (`--out` picks another folder).
   The folder is git-ignored. Private keys are never printed. Only private IPv4 addresses,
   `localhost` and `*.local` names are accepted (the CA could not vouch for anything else).
2. Restart the app. When `certs\server.pem` and `certs\server.key` exist it serves the app over
   HTTPS on port **8766**, and port 8765 only serves an install page, the CA certificate
   (`/ca.crt`) and redirects everything else to HTTPS. When they are missing or cannot be read,
   port 8765 serves only a 503 page saying so (and the log says it too); the app, the API and
   the login are not served at all. Plain HTTP for the whole app needs `--allow-http`.
3. On the phone open `http://<pc-lan-ip>:8765` and follow the steps on the page: download the
   certificate, install it under *Settings → Security & privacy → More security settings →
   Encryption & credentials → Install a certificate → CA certificate* (names vary slightly by
   phone), open `https://<pc-lan-ip>:8766`, then Chrome menu → *Install app*.

The server certificate is valid for 397 days. Re-running `make-certs` renews only the server
certificate and keeps the CA, so the phone does not need anything new; restart the app
afterwards. `--force-ca` replaces the CA (the phone then needs the new `ca.crt`). If the PC's IP
changes, re-run it with the new `--ip`.

Paths and the port can be changed with `--https-port`, `--cert`, `--key`, `--ca-cert` or the
`https` block in the config (relative paths are resolved against the config file's folder).

### Command line

```
plex-couch [--host 0.0.0.0] [--port 8765] [--https-port 8766] [--cert certs/server.pem]
           [--key certs/server.key] [--ca-cert certs/ca.crt] [--config config.local.json]
           [--dry-run] [--allow-http] [--no-tray]
plex-couch --set-pin <digits> [--config config.local.json]
plex-couch --setup-ntfy [--new-topic] [--config config.local.json]
plex-couch --demo --host 127.0.0.1 [--port 8765]
plex-couch make-certs --ip <lan-ip> [--ip ...] [--dns localhost] [--out certs] [--force-ca]
```

`--config` defaults to `config.local.json` next to the exe. `--dry-run` logs monitor and power
actions instead of executing them, and makes the background jobs read-only (see [Background jobs](jobs.md)).
`--allow-http` serves the whole app over plain HTTP when no usable certificate is found (by
default only a 503 page is served then). `--demo` serves the UI with fake data and no login, for
screenshots and UI work; it refuses to start unless the host is `127.0.0.1`, never executes any
action and runs no background job. Open `/#login` to see the login keypad in demo mode.
`--no-tray` starts without the system-tray icon (see [Tray icon](#tray-icon)); the one-shot
commands (`--set-pin`, `--setup-ntfy`, `make-certs`) never show one. Options can be abbreviated to a unique prefix (`--allow` = `--allow-http`), `-h` prints the
help, and a usage error exits with code 2.

Logs go to `plex-couch.log` next to the exe (rotating, 1 MB x 2). The exe has no console when
started by Task Scheduler, so check that file if something does not work. The DV strip job also
writes its own log (`jobs.strip_dv.log`).

