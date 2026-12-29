//! The engines the UI drives, bundled into one cheap-to-clone handle.
//!
//! Every field is either `Arc` or already cheap to clone, so a page can keep a
//! copy without thinking about lifetimes. The one job this type really does is
//! [`Backend::offload`]: it moves work off the GLib main loop onto the tokio
//! runtime and hands the result back, which is the only safe way for a GTK
//! callback to touch any of these engines.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::aria2::Aria2Client;
use crate::db::Database;
use crate::gallery::GalleryEngine;
use crate::network::ProxyManager;
use crate::processor::MediaQueue;
use crate::torrent::TorrentEngine;
use crate::wget::WgetEngine;
use crate::ytdlp::VideoEngine;

/// How long a published-digest lookup may hold a download up.
const CHECKSUM_LOOKUP: Duration = Duration::from_secs(8);

struct Handoff {
    created: Instant,
    result: Arc<tokio::sync::OnceCell<String>>,
}

#[derive(Clone)]
pub struct Backend {
    pub aria2: Aria2Client,
    /// `None` when the BitTorrent session could not be started; the Torrents
    /// page shows the reason instead of pretending to work.
    pub torrents: Option<Arc<TorrentEngine>>,
    pub gallery: Arc<GalleryEngine>,
    pub video: Arc<VideoEngine>,
    pub wget: Arc<WgetEngine>,
    pub proxies: Arc<ProxyManager>,
    pub media: Arc<MediaQueue>,
    pub archives: Arc<crate::archive::ArchiveQueue>,
    pub mirrors: Arc<crate::mirror::MirrorEngine>,
    pub db: Database,
    pub download_dir: PathBuf,
    /// Where Snatch installs tools for itself.
    pub managed_bin_dir: PathBuf,
    /// Live settings, shared with every engine that reads them.
    pub settings: Arc<std::sync::RwLock<crate::settings::Settings>>,
    settings_path: PathBuf,
    apply_lock: Arc<tokio::sync::Mutex<()>>,
    admission: Arc<tokio::sync::Mutex<()>>,
    handoffs: Arc<std::sync::Mutex<HashMap<String, Handoff>>>,
    shutting_down: Arc<AtomicBool>,
    /// Handed to each new scrape so its progress reaches the UI.
    pub gallery_events: tokio::sync::mpsc::Sender<crate::gallery::GalleryEvent>,
    /// Handed to each new extraction so its progress reaches the UI.
    pub video_events: tokio::sync::mpsc::Sender<crate::ytdlp::VideoEvent>,
    /// Handed to each wget download so its progress reaches the UI.
    pub wget_events: tokio::sync::mpsc::Sender<crate::wget::WgetEvent>,
    /// Handed to each crawl so its progress reaches the UI.
    pub mirror_events: tokio::sync::mpsc::Sender<crate::mirror::MirrorEvent>,
    handle: tokio::runtime::Handle,
}

impl Backend {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        aria2: Aria2Client,
        torrents: Option<Arc<TorrentEngine>>,
        gallery: Arc<GalleryEngine>,
        video: Arc<VideoEngine>,
        wget: Arc<WgetEngine>,
        proxies: Arc<ProxyManager>,
        media: Arc<MediaQueue>,
        archives: Arc<crate::archive::ArchiveQueue>,
        mirrors: Arc<crate::mirror::MirrorEngine>,
        db: Database,
        download_dir: PathBuf,
        managed_bin_dir: PathBuf,
        settings: Arc<std::sync::RwLock<crate::settings::Settings>>,
        settings_path: PathBuf,
        gallery_events: tokio::sync::mpsc::Sender<crate::gallery::GalleryEvent>,
        video_events: tokio::sync::mpsc::Sender<crate::ytdlp::VideoEvent>,
        wget_events: tokio::sync::mpsc::Sender<crate::wget::WgetEvent>,
        mirror_events: tokio::sync::mpsc::Sender<crate::mirror::MirrorEvent>,
        handle: tokio::runtime::Handle,
    ) -> Self {
        Self {
            aria2,
            torrents,
            gallery,
            video,
            wget,
            proxies,
            media,
            archives,
            mirrors,
            db,
            download_dir,
            managed_bin_dir,
            settings,
            settings_path,
            apply_lock: Arc::new(tokio::sync::Mutex::new(())),
            admission: Arc::new(tokio::sync::Mutex::new(())),
            handoffs: Arc::default(),
            shutting_down: Arc::default(),
            gallery_events,
            video_events,
            wget_events,
            mirror_events,
            handle,
        }
    }

    /// Run a future on the tokio runtime and await it from the GLib main loop.
    pub async fn offload<T, F>(&self, future: F) -> Result<T>
    where
        F: Future<Output = Result<T>> + Send + 'static,
        T: Send + 'static,
    {
        let (tx, rx) = futures::channel::oneshot::channel();
        self.handle.spawn(async move {
            let _ = tx.send(future.await);
        });
        rx.await.context("the background task was cancelled")?
    }

    /// Spawn a detached background task on the tokio runtime.
    pub fn spawn<F>(&self, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.handle.spawn(future);
    }

    /// A snapshot of the current settings.
    pub fn settings(&self) -> crate::settings::Settings {
        self.settings
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    /// Persist new settings and apply everything that can change live.
    ///
    /// Returns the settings that need a restart to take effect, so the UI can
    /// say so rather than leaving the user wondering.
    pub async fn apply_settings(
        &self,
        next: crate::settings::Settings,
    ) -> Result<Vec<&'static str>> {
        let _apply = self.apply_lock.lock().await;
        let next = next.clamped();

        // A folder that cannot be used is refused here, with the reason,
        // rather than saved and discovered at the next launch.
        if let Some(chosen) = next.download_dir_override() {
            crate::settings::prepare_download_dir(&chosen).with_context(|| {
                format!("the download folder {} cannot be used", chosen.display())
            })?;
        }

        let previous = {
            let mut guard = self
                .settings
                .write()
                .unwrap_or_else(|poison| poison.into_inner());
            next.save(&self.settings_path)
                .context("could not save settings")?;
            std::mem::replace(&mut *guard, next.clone())
        };

        // Per-download options apply to the next download immediately.
        self.aria2
            .set_download_options(next.aria2_download_options());
        self.aria2.set_categorise(next.download.categorise);

        // The short list aria2 accepts while running.
        let live_result = self
            .aria2
            .change_global_options(next.aria2_live_options())
            .await;

        // The upload cap is the one torrent setting librqbit changes live.
        if previous.torrent.max_upload_kib != next.torrent.max_upload_kib
            && let Some(engine) = &self.torrents
        {
            engine.set_upload_limit_kib(next.torrent.max_upload_kib);
        }

        // Anything read only at spawn time needs aria2 or the session
        // restarted; say which rather than silently doing nothing.
        let mut restart_needed = Vec::new();
        if previous.download.allocation != next.download.allocation {
            restart_needed.push("file allocation");
        }
        if previous.download.auto_save_interval != next.download.auto_save_interval {
            restart_needed.push("resume-data writing");
        }
        if previous.download.retries != next.download.retries
            || previous.download.retry_wait_seconds != next.download.retry_wait_seconds
        {
            restart_needed.push("retry policy");
        }
        if previous.download.check_certificate != next.download.check_certificate {
            restart_needed.push("certificate checking");
        }
        // `--user-agent` is a spawn-time option too, and the one most likely
        // to be changed to get past a site that refuses the default.
        if previous.download.user_agent != next.download.user_agent {
            restart_needed.push("the user agent");
        }
        if previous.torrent.enable_dht != next.torrent.enable_dht
            || previous.torrent.accept_incoming != next.torrent.accept_incoming
            || previous.torrent.max_peers != next.torrent.max_peers
            || previous.torrent.seed_ratio != next.torrent.seed_ratio
        {
            restart_needed.push("BitTorrent networking");
        }
        if previous.interface.download_dir != next.interface.download_dir {
            restart_needed.push("download folder");
        }
        live_result.context("settings were saved, but aria2 could not apply its live options")?;
        Ok(restart_needed)
    }

    /// Change one thing about the settings and save, atomically.
    ///
    /// The read, the change and the write all happen under the lock, so two
    /// incidental updates in flight at once -- the page switch and the
    /// drawer toggle fire together when the sidebar is collapsed -- cannot
    /// overwrite each other's field. Nothing is written when the change
    /// turned out to be a no-op.
    pub fn update_settings(
        &self,
        change: impl FnOnce(&mut crate::settings::Settings),
    ) -> Result<()> {
        let mut guard = self
            .settings
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut next = guard.clone();
        change(&mut next);
        if next == *guard {
            return Ok(());
        }
        next.save(&self.settings_path)
            .context("could not save settings")?;
        *guard = next;
        Ok(())
    }

    /// Look for a digest published beside a file, before it is queued.
    ///
    /// One place for both entry points -- the window and the browser socket
    /// -- so "Verify downloads" means the same thing whichever way a file
    /// arrives. A miss is `None`, never an error: most downloads have no
    /// published digest, and a server that never answers must not hold up
    /// the download it was only ever going to annotate, which is what the
    /// cap is for.
    pub async fn discover_checksum(
        &self,
        url: &str,
        filename: &str,
    ) -> Option<(crate::checksum::Checksum, String)> {
        let proxy = self
            .proxies
            .resolve_for("checksum", crate::network::Engine::Http)
            .inspect_err(|error| log::debug!("no checksum lookup: {error:#}"))
            .ok()?;
        let client = match self.proxies.client(proxy.as_ref()) {
            Ok(client) => client,
            Err(error) => {
                log::debug!("no checksum lookup: {error:#}");
                return None;
            }
        };
        tokio::time::timeout(
            CHECKSUM_LOOKUP,
            crate::checksum::discover(&client, url, filename),
        )
        .await
        .ok()
        .flatten()
    }

    /// Admit a plain download through the same path for the UI and native host.
    pub async fn queue_download(
        &self,
        request: crate::types::DownloadRequest,
        discover_checksum: bool,
    ) -> Result<String> {
        self.ensure_accepting()?;
        request.validate()?;
        let Some(id) = request.handoff_id.as_deref() else {
            return self.admit_download(request, discover_checksum).await;
        };
        if id.len() != 36
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        {
            anyhow::bail!("the browser handoff ID is invalid");
        }
        let receipt = {
            let mut handoffs = self
                .handoffs
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            handoffs.retain(|_, entry| entry.created.elapsed() < Duration::from_secs(600));
            if handoffs.len() >= 4096 && !handoffs.contains_key(id) {
                anyhow::bail!("too many pending browser handoffs");
            }
            handoffs
                .entry(id.to_owned())
                .or_insert_with(|| Handoff {
                    created: Instant::now(),
                    result: Arc::default(),
                })
                .result
                .clone()
        };
        receipt
            .get_or_try_init(|| self.admit_download(request, discover_checksum))
            .await
            .cloned()
    }

    async fn admit_download(
        &self,
        mut request: crate::types::DownloadRequest,
        discover_checksum: bool,
    ) -> Result<String> {
        let settings = self.settings();
        if discover_checksum && request.checksum.is_none() && settings.download.verify_downloads {
            let name = request.display_name();
            if let Some((checksum, source)) = self.discover_checksum(&request.url, &name).await {
                log::info!("verifying {name} against {source}");
                request.checksum = Some(checksum.aria2_value());
            }
        }

        let _admission = self.admission.lock().await;
        self.ensure_accepting()?;
        let now = crate::settings::now_unix();
        let minute = local_minute();
        let start = request.start_at.filter(|at| *at > now);
        if settings.download.engine == crate::settings::HttpEngine::Wget {
            if !settings.schedule.allows(minute)
                && let Some(opening) = crate::settings::parse_hhmm(&settings.schedule.start)
            {
                let next = crate::settings::next_occurrence(now, minute, opening);
                request.start_at = Some(start.map_or(next, |time| time.max(next)));
            }
            return self
                .wget
                .start(
                    request,
                    settings,
                    self.proxies.clone(),
                    self.wget_events.clone(),
                )
                .map(|id| id.to_string());
        }

        let hold = start.or_else(|| (!settings.schedule.allows(minute)).then_some(now));
        let Some(start_at) = hold else {
            return self.aria2.add_uri(&request, None).await;
        };

        // Use a known GID and persist first. If the RPC acknowledgement is
        // lost, the scheduler can still reconcile whichever state aria2 owns.
        let secret = crate::aria2::random_secret();
        let gid = &secret[..16];
        self.db
            .schedule_start(gid.to_owned(), request.display_name(), start_at)
            .await?;
        self.aria2.add_uri(&request, Some(gid)).await
    }

    /// Enforce the download window and return the current scheduled starts.
    pub async fn reconcile_schedule(&self) -> Result<Vec<(String, String, i64)>> {
        let _admission = self.admission.lock().await;
        let now = crate::settings::now_unix();
        let rows = self.db.scheduled_starts().await?;
        if !self.settings().schedule.allows(local_minute()) {
            let downloads = self.aria2.snapshot().await?;
            for job in downloads
                .into_iter()
                .filter(|job| matches!(job.status.as_str(), "active" | "waiting"))
            {
                if !rows.iter().any(|(gid, _, _)| gid == &job.gid) {
                    self.db
                        .schedule_start(job.gid.clone(), job.gid.clone(), now)
                        .await?;
                }
                if let Err(error) = self.aria2.pause(&job.gid).await {
                    log::debug!("could not pause {} for its schedule: {error:#}", job.gid);
                }
            }
        } else {
            let mut released = Vec::new();
            for (gid, _, start_at) in rows.iter().filter(|(_, _, at)| *at <= now) {
                match self.aria2.unpause(gid).await {
                    Ok(()) => released.push(gid.clone()),
                    Err(error) => {
                        let message = format!("{error:#}").to_ascii_lowercase();
                        if message.contains("not found")
                            || message.contains("not paused")
                            || message.contains("cannot be unpaused")
                        {
                            released.push(gid.clone());
                        } else {
                            log::debug!("could not release {gid} at {start_at}: {error:#}");
                        }
                    }
                }
            }
            self.db.unschedule_starts(released).await?;
        }
        self.db.scheduled_starts().await
    }

    pub fn ensure_accepting(&self) -> Result<()> {
        if self.shutting_down.load(Ordering::Acquire) {
            anyhow::bail!("Snatch is closing");
        }
        Ok(())
    }

    pub fn begin_shutdown(&self) -> bool {
        !self.shutting_down.swap(true, Ordering::AcqRel)
    }

    pub async fn drain(&self) {
        self.video.begin_shutdown();
        self.gallery.begin_shutdown();
        self.wget.begin_shutdown();
        self.mirrors.begin_shutdown();
        while self.jobs_in_progress() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub fn jobs_in_progress(&self) -> bool {
        self.gallery.running_count() > 0
            || self.video.running_count() > 0
            || self.wget.running_count() > 0
            || self.media.outstanding() > 0
            || self.archives.outstanding() > 0
            || self.mirrors.running_count() > 0
    }

    /// The torrent engine, or a readable error when it never started.
    pub fn torrents(&self) -> Result<Arc<TorrentEngine>> {
        self.torrents
            .clone()
            .context("the BitTorrent session is not running")
    }
}

fn local_minute() -> u32 {
    crate::gtk::glib::DateTime::now_local()
        .map(|now| (now.hour() * 60 + now.minute()) as u32)
        .unwrap_or_default()
}
