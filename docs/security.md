# Security and resource use

## Security notes

- **LAN only. Never expose this app to the internet** (no port forwarding, no reverse proxy).
  It can shut down your PC.
- **HTTPS is required.** With certificates the app itself is only served over HTTPS (TLS 1.2+)
  with `Strict-Transport-Security: max-age=31536000`; the plain-HTTP port only offers the
  install page, the CA certificate and redirects (no HSTS there). The session cookie gets the
  `Secure` flag over HTTPS. If the certificate or key is missing or unreadable, the app does not
  fall back to plain HTTP: port 8765 answers every request with a 503 page that says to run
  `plex-couch make-certs`, and the log says the same. Plain HTTP for the whole app only runs
  with an explicit `--allow-http`.
- **The local CA is name-constrained.** Its certificate carries a critical X.509
  `nameConstraints` extension that permits only private IPv4 ranges (192.168.0.0/16, 10.0.0.0/8,
  172.16.0.0/12), loopback (127.0.0.0/8), `localhost` and `*.local` names. Even if `ca.key` were
  stolen, certificates it signs for public web sites would be rejected by the phone, so
  installing it does not let anyone intercept your normal browsing. The CA also permits no
  e-mail names (`permitted;email:.invalid`) and carries `extendedKeyUsage = serverAuth`, so it is
  good for TLS server certificates only. Still keep `certs\` private and never commit it.
- Requests from non-private, non-loopback addresses are rejected with 403.
- **Host allowlist** (against DNS rebinding): every listener answers only requests whose `Host`
  is an IP address (IPv4 or IPv6), `localhost` or a `*.local` name, or a name you list in the
  config (`"allowed_hosts": ["plexpc.lan"]`). Anything else, including a missing `Host`, gets
  `421 Misdirected Request`.
- At most 64 connections per port at once (more are closed right away), and a connection that
  sends nothing for 15 seconds (the TLS handshake included) is dropped.
- Login with a 4-6 digit PIN; the PIN is stored only as a salted PBKDF2-HMAC-SHA256 hash
  (200k iterations) and verified in constant time.
- Brute-force protection: 5 wrong PINs from one IP lock that IP for 10 minutes. Each attempt
  is counted *before* the PIN is checked, so parallel requests cannot get more than 5 checks per
  lockout; PINs are checked one at a time and at most 4 login requests are handled at once
  (more get a 429). After 20 failed attempts within an hour in total, IPs that have not logged
  in successfully in the last 30 days may try only once a minute (all of them together); IPs
  that have logged in before are not slowed down, so another device on the network cannot lock
  you out. Those IPs are remembered for 30 days in `state.local.json` (git-ignored).
- Sessions are HMAC-signed cookies (`HttpOnly; SameSite=Strict`) valid for 30 days and renewed
  automatically when less than 15 days are left, so a phone in use stays logged in. *Ieși din
  cont* logs out that phone (the cookie is deleted). *Ieși de pe toate dispozitivele* (PC tab)
  invalidates every session at once: each token carries a session epoch kept in the config
  (`session_epoch`), and the button increments it. Changing the PIN also invalidates all
  sessions.
- Every state-changing call is a POST that must carry the `X-Requested-With: plex-couch`
  header (CSRF guard). Strict Content-Security-Policy, no third-party resources.
- The service worker caches the static app shell and, in a separate bounded cache (300
  entries, least recently used out), poster images; it never caches `/api/*` (the server keeps
  `Cache-Control: no-store`). The page itself keeps the last good answer of each screen on the
  phone: the status in local storage, `/api/series`, `/api/series/<id>`, `/api/movies/<id>`,
  `/api/convert` and `/api/subs` in the Cache API (never a POST, never the login). It is shown
  only after the app shell loads, and it is removed on logout, on "logout everywhere" and when
  the server answers 401.
- Tracker URLs (which contain your passkey), API keys and tokens are never logged or returned
  by the API.
- `config.local.json` contains the PIN hash, the cookie secret and the ntfy topic; it is
  git-ignored, like `state.local.json` and `seed-ledger.json`.
- **Keep the secrets readable only by you.** `make-certs` restricts `ca.key` and `server.key`
  itself (it removes inherited permissions with `icacls` and grants only you and SYSTEM). Do the
  same for the config and the rest of the certs folder, for example in PowerShell from the
  folder of the exe:

  ```
  icacls config.local.json /inheritance:r /grant:r "${env:USERNAME}:F" "SYSTEM:F"
  icacls certs /inheritance:r /grant:r "${env:USERNAME}:(OI)(CI)F" "SYSTEM:(OI)(CI)F"
  ```

  (`cmd.exe`: use `"%USERNAME%:F"`.) Run Plex Couch as that same user.
- Requests to Radarr, Sonarr, Bazarr and Plex that carry an API key or token never follow an
  HTTP redirect, so a key is never sent to another address. The Plex token always goes in the
  `X-Plex-Token` header, never in a URL; besides the local Plex server it is sent only to plex.tv
  (`jobs.watchlist.discover_url`) to read your Watchlist.
- Notifications are sent from the PC to the ntfy server as JSON over HTTPS; they carry only
  movie and show titles, free disk space and the shutdown notice.
- The background jobs delete things (Sonarr series with their files, torrents with their
  download copy) only under the rules in [jobs.md](jobs.md) and `CLAUDE.md`; try them with `--dry-run` first and read the log.

## Resource use

One process with a small async runtime (two worker threads, plus a thread for the DV strip job,
one for the tray icon and short-lived ones for blocking calls). It typically uses about 8-20 MB
of RAM (the tray icon accounts for about 3 MB of that) and next to no CPU between polls; ffmpeg
runs only while a file is remuxed, at below-normal priority.

