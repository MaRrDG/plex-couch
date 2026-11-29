//! Background jobs, started once at startup by [`spawn_all`] (never in demo).
//!
//! - `auto-monitor` loop (Phase 2a): `logic::power::spawn_auto_monitor`.
//! - `notify` loop (Phase 2a): `logic::notify::spawn_notify_loop`.
//! - [`watchlist`] sync every 3 min (with [`watchlist_alt`], the Radarr alternative-title
//!   search), [`strip_dv`] every 5 min, [`seed_keeper`] every 5 min
//!   (Phase 2b; plan "New behaviour"), [`library_cleanup`] every 5 min (deletes watched
//!   seasons / movies from the library once the download copy is gone; dry-run by default).
//! - [`ratio_boost`] every 60 min (off by default): keeps up to 3 fresh freeleech FileList
//!   torrents seeding in the qBittorrent category `ratio` for 48 h, for the tracker ratio.
//! - [`season_guard`] every 30 s (on by default): Sonarr adds its torrents stopped; a 0-byte one
//!   is started when every episode it maps to is monitored, removed with a blocklist when not.
//! - [`convert`]: the TV conversion, batches on request from the PC tab, its revert pass
//!   every 5 min.
//! - [`subs`]: one paced Bazarr RO subtitle search every 3 min, next episode first; with
//!   [`subs_translate`], a Gemini translation (via Bazarr) from English: the ones the user
//!   queues ([`subs_manual`], at once), and, with `jobs.subs.auto_translate`, the ones the
//!   search finds nothing for.
//!
//! Rules for every job: honour `app.dry_run` (never delete, import, remux or rescan in
//! dry-run; only log what would happen), use the service URLs from the config (tests run
//! the exe with every service on a closed port), and stop when [`Stop`] fires.

pub mod common;
pub mod convert;
pub mod library_cleanup;
pub mod ratio_boost;
pub mod season_guard;
pub mod seed_keeper;
pub mod strip_dv;
pub mod subs;
pub mod subs_manual;
pub mod subs_translate;
pub mod watchlist;
pub mod watchlist_alt;
#[cfg(test)]
pub mod testutil;

use crate::app::AppState;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

/// Shutdown signal for the loops. Clone one per job.
#[derive(Clone)]
pub struct Stop {
    rx: watch::Receiver<bool>,
}

/// The sending side, kept by `cli` to stop everything.
pub struct StopHandle {
    tx: watch::Sender<bool>,
}

pub fn stop_pair() -> (StopHandle, Stop) {
    let (tx, rx) = watch::channel(false);
    (StopHandle { tx }, Stop { rx })
}

impl StopHandle {
    pub fn stop(&self) {
        let _ = self.tx.send(true);
    }
}

impl Stop {
    pub fn is_stopped(&self) -> bool {
        *self.rx.borrow()
    }

    /// `stop.wait(timeout)`: sleep up to `d`; true if the app is stopping.
    pub async fn sleep(&mut self, d: Duration) -> bool {
        if self.is_stopped() {
            return true;
        }
        let woke = tokio::select! {
            _ = tokio::time::sleep(d) => false,
            r = self.rx.wait_for(|v| *v) => r.is_ok(),
        };
        woke || self.is_stopped()
    }
}

/// Start every background job. Nothing runs in demo mode.
pub fn spawn_all(app: Arc<AppState>, stop: Stop) {
    if app.demo {
        return;
    }
    crate::logic::power::spawn_auto_monitor(app.clone(), stop.clone());
    crate::logic::notify::spawn_notify_loop(app.clone(), stop.clone());
    watchlist::spawn(app.clone(), stop.clone());
    strip_dv::spawn(app.clone(), stop.clone());
    seed_keeper::spawn(app.clone(), stop.clone());
    library_cleanup::spawn(app.clone(), stop.clone());
    ratio_boost::spawn(app.clone(), stop.clone());
    season_guard::spawn(app.clone(), stop.clone());
    convert::spawn(app.clone(), stop.clone());
    subs::spawn(app, stop);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stop_wakes_sleepers() {
        let (h, mut s) = stop_pair();
        assert!(!s.sleep(Duration::from_millis(1)).await);
        let mut s2 = s.clone();
        let t = tokio::spawn(async move { s2.sleep(Duration::from_secs(30)).await });
        h.stop();
        assert!(t.await.unwrap());
        assert!(s.sleep(Duration::from_secs(30)).await);
    }
}
