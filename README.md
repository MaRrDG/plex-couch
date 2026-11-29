# plex-couch

A tiny self-hosted web app that turns your phone into a couch remote for the Windows PC that
runs your Plex server. From the sofa you can turn the PC monitors off/on, shut down or restart
the PC, and see what is playing, downloading, waiting and seeding. In the background it keeps
the Plex Watchlist, Radarr, Sonarr and qBittorrent in step: it syncs the Watchlist, starts the
next season of a show you are watching, strips Dolby Vision from files your TV cannot play and
deletes torrents once they have seeded long enough and you have watched them.

It is a single Rust executable (`plex-couch.exe`) with the web UI built in.

Not affiliated with or endorsed by Plex Inc.

> The UI text is in **Romanian**. The display name defaults to "Plex Couch" and can be changed
> with `app_name` in the config file.

## At a glance

- **Four tabs**, switched by tapping the tab bar or by swiping left/right:
  - **Acasă**: what is on the TV, monitors, power, downloads and the FileList event switch.
  - **Filme**: the library and what comes next, as a poster grid.
  - **Seriale**: series, episodes, Romanian subtitles and the TV conversion.
  - **PC**: seeding, disk, services, notifications, shut down.
- **Installable PWA over HTTPS** with a local, name-constrained CA. When the PC is off or you
  are away from home, it opens on the last data it saw.
- **Background jobs**:
  - Watchlist sync, auto import and Sonarr cleanup.
  - Next season once 2 episodes are left, with a season guard that drops wrong-season grabs
    before they reach the tracker.
  - Dolby Vision strip.
  - Seed keeper (FileList hit & run aware).
  - Library cleanup.
  - Ratio boost, with a FileList event mode.
  - Paced Romanian subtitles and on-demand Gemini translation.
  - Conversion of Hi10P files for the TV.
- **Phone notifications** through [ntfy](https://ntfy.sh).
- About 8-20 MB of RAM and next to no CPU between polls.

## Documentation

| Doc | What is in it |
| --- | --- |
| [docs/features.md](docs/features.md) | Every screen and control of the app. |
| [docs/jobs.md](docs/jobs.md) | What each background job does, when, and its safety rules. |
| [docs/setup.md](docs/setup.md) | Requirements, build, setup, configuration, ntfy, HTTPS, command line. |
| [docs/security.md](docs/security.md) | Security notes and resource use. |
| [docs/development.md](docs/development.md) | Design system, icon, tests and checks. |
| [docs/design-system/](docs/design-system/) | The "Cinema" UI rules, tokens and components. |
| [CLAUDE.md](CLAUDE.md) | The house rules for this setup (one season at a time, FileList seeding, the TV's limits, build and git), for people and agents alike. |

## Quick start

```
cargo build --release
copy config.example.json config.local.json
.\plex-couch.exe --set-pin 123456
.\plex-couch.exe make-certs --ip <lan-ip> --ip 127.0.0.1 --dns localhost
.\plex-couch.exe --host 0.0.0.0 --port 8765
```

The full steps (services, tokens, firewall, installing the app on Android) are in
[docs/setup.md](docs/setup.md).

## License

MIT, see [LICENSE](LICENSE).
