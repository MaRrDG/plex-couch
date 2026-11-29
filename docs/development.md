# Development

## Design system

`docs/design-system/` holds the rules (`README.md`), the tokens (`tokens.json`) and one folder per
component with its rules and a reference preview. `static/tokens.css` is generated from the
tokens; after changing `tokens.json` run:

```
cargo run --example build_tokens              # writes static/tokens.css
cargo run --example build_tokens -- --check   # exits 1 if static/tokens.css is out of date
```

The static files are embedded in the exe at build time, so rebuild after changing them.
`static/style.css` uses only those variables for colours, spacing, radii and sizes. The UI font
is [Figtree](https://github.com/erikdkennedy/figtree) (SIL Open Font License 1.1, see
`static/fonts/OFL.txt`), self-hosted as two variable woff2 files (latin and latin-ext, weights
400-700) so the app works offline and Romanian diacritics render in the same face.

The exe has its own icon (Explorer, Task Manager, the tray): `assets/plex-couch.ico`, drawn from
the shapes of `static/icon.svg` at 16, 24, 32, 48 and 256 px, and embedded by `build.rs` at build
time. After changing `icon.svg`, update the shapes in `src/icon.rs` and run:

```
cargo run --example make_icon              # writes assets/plex-couch.ico
cargo run --example make_icon -- --check   # exits 1 if assets/plex-couch.ico is out of date
```

## Tests and checks

```
cargo test
cargo clippy --all-targets -- -D warnings
cargo run --example build_tokens -- --check
cargo run --example make_icon -- --check
```

The unit tests live next to the code and cover the pure logic (hit & run rule, tracker
matching, IP checks, session tokens, PIN hashing, lockouts, Romanian status text, auto-monitor
decisions, release-name parsing, torrent-to-movie matching, the ntfy payload, the movie-ready
and low-disk notifications, the after-movie shutdown decisions, the CA name constraints, the
address the tray icon opens, the generated icon) and the
background jobs against fake Radarr/Sonarr/Plex/qBittorrent servers and a fake ffmpeg: the
watchlist guards, the next-season rule, the DV strip replacement and its failure paths, the
seed keeper's ledger and every keep/delete case. The tests in `tests/` run the real listeners:
`security.rs` covers the hardening (parallel login bursts, the session epoch and renewal, the
Host allowlist, the HTTPS-required startup with the exe in a child process, LAN-only TV
sessions, cancelling after the shutdown command ran with `shutdown.exe` replaced by a stub, the
connection cap and timeout, upstream redirects), `web.rs` the routes, poster proxy, static
files, the generated tokens.css and HTTPS with certificates from `make-certs`, and `cli.rs` the
flags and `make-certs` validation. No test needs the network, a real service or admin rights;
the services point at closed local ports.

