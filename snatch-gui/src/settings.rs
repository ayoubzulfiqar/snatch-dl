//! User-configurable settings, persisted as JSON.
//!
//! Where a setting can be applied matters, and the three cases behave very
//! differently:
//!
//! * **Live, globally.** aria2's `changeGlobalOption` accepts only a short
//!   list — concurrency and the overall speed caps among them. Those take
//!   effect immediately.
//! * **Per download, at add time.** `split`, `max-connection-per-server` and
//!   friends are per-download options. Changing them affects new downloads;
//!   ones already running keep the settings they were started with.
//! * **At spawn only.** `file-allocation`, `auto-save-interval` and the disk
//!   cache are read when aria2 starts, so changing them needs a restart.
//!
//! The Settings page states which is which rather than pretending everything
//! is instant.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Which program performs plain HTTP/FTP downloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HttpEngine {
    /// aria2 with segmented connections. The default and the fastest.
    #[default]
    Aria2,
    /// Wget2, which is also multithreaded. Useful when aria2 is unavailable
    /// or a site behaves badly with aria2's connection pattern.
    Wget,
}

impl HttpEngine {
    pub const ALL: [HttpEngine; 2] = [HttpEngine::Aria2, HttpEngine::Wget];

    pub fn label(self) -> &'static str {
        match self {
            HttpEngine::Aria2 => "aria2 (segmented, recommended)",
            HttpEngine::Wget => "Wget2 (multithreaded)",
        }
    }
}

/// How aria2 reserves space for a file before writing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Allocation {
    /// No preallocation. Fastest to start, most prone to fragmentation.
    None,
    /// `fallocate`: instant on ext4, XFS and Btrfs. The sane default.
    #[default]
    Falloc,
    /// Write zeroes. Portable but slow on a large file.
    Prealloc,
}

impl Allocation {
    pub const ALL: [Allocation; 3] = [Allocation::None, Allocation::Falloc, Allocation::Prealloc];

    pub fn label(self) -> &'static str {
        match self {
            Allocation::None => "None — start instantly",
            Allocation::Falloc => "fallocate — instant on ext4, XFS, Btrfs",
            Allocation::Prealloc => "Preallocate — portable but slow",
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Allocation::None => "none",
            Allocation::Falloc => "falloc",
            Allocation::Prealloc => "prealloc",
        }
    }
}

/// Download tuning. The defaults are what aggressive segmenting looks like.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct DownloadSettings {
    pub engine: HttpEngine,
    /// Segments per download. aria2 caps this at 16 per server.
    pub split: u32,
    /// Simultaneous connections to one host.
    pub connections_per_server: u32,
    /// Never split a file smaller than this many mebibytes.
    pub min_split_mib: u32,
    /// Downloads running at once.
    pub concurrent_downloads: u32,
    /// Overall cap in KiB/s. 0 means unlimited.
    pub max_overall_down_kib: u64,
    /// Per-download cap in KiB/s. 0 means unlimited.
    pub max_per_download_kib: u64,
    pub retries: u32,
    pub retry_wait_seconds: u32,
    pub allocation: Allocation,
    /// Verify TLS certificates. Turning this off is a real risk.
    pub check_certificate: bool,
    /// Seconds between control-file writes. 0 disables periodic writes, so no
    /// `.aria2` file appears while downloading — at the cost of losing resume
    /// data if the machine loses power mid-download.
    pub auto_save_interval: u32,
    pub user_agent: String,
    /// File the download into a subfolder chosen by its type, instead of
    /// dropping everything into one directory.
    pub categorise: bool,
    /// Look for a digest published beside the file and check the download
    /// against it. Costs one or two extra requests to the same host per
    /// download, which is why it can be turned off.
    #[serde(default = "yes")]
    pub verify_downloads: bool,
    /// Unpack a downloaded archive into a folder beside it.
    #[serde(default = "yes")]
    pub extract_archives: bool,
    /// Delete the archive once its contents are safely out. Off by default:
    /// deleting something the user downloaded should be asked for.
    #[serde(default)]
    pub delete_archives_after: bool,
}

/// serde default for a flag that should be on unless a settings file written
/// before it existed says otherwise.
fn yes() -> bool {
    true
}

impl Default for DownloadSettings {
    fn default() -> Self {
        Self {
            engine: HttpEngine::default(),
            split: 16,
            connections_per_server: 16,
            min_split_mib: 1,
            concurrent_downloads: 5,
            max_overall_down_kib: 0,
            max_per_download_kib: 0,
            retries: 5,
            retry_wait_seconds: 3,
            allocation: Allocation::default(),
            check_certificate: true,
            auto_save_interval: 60,
            user_agent: "Mozilla/5.0 (X11; Linux x86_64; rv:128.0) Gecko/20100101 Firefox/128.0"
                .to_owned(),
            categorise: true,
            verify_downloads: true,
            extract_archives: true,
            delete_archives_after: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct TorrentSettings {
    /// Overall upload cap in KiB/s. 0 means unlimited.
    pub max_upload_kib: u64,
    /// Stop seeding once this ratio is reached. 0 means seed indefinitely.
    pub seed_ratio: f64,
    pub enable_dht: bool,
    /// Accept incoming peers. Disabled automatically when a SOCKS5 proxy is
    /// set, because a public listener would advertise the real address.
    pub accept_incoming: bool,
    pub max_peers: u32,
}

impl Default for TorrentSettings {
    fn default() -> Self {
        Self {
            max_upload_kib: 0,
            seed_ratio: 0.0,
            enable_dht: true,
            accept_incoming: true,
            max_peers: 100,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct MediaSettings {
    /// Embed metadata and chapters in extracted video.
    pub embed_metadata: bool,
    pub write_subtitles: bool,
    /// MP3 bitrate used by "Extract Audio".
    pub audio_bitrate_kbps: u32,
    /// Write `info.json` beside scraped galleries.
    pub gallery_metadata: bool,
    /// Re-download gallery files that already exist.
    pub gallery_overwrite: bool,
}

impl Default for MediaSettings {
    fn default() -> Self {
        Self {
            embed_metadata: true,
            write_subtitles: false,
            audio_bitrate_kbps: 192,
            gallery_metadata: true,
            gallery_overwrite: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct InterfaceSettings {
    /// Show a desktop notification when a download finishes.
    pub notify_on_finish: bool,
    /// Watch the clipboard and offer to download links copied elsewhere.
    pub watch_clipboard: bool,
    /// What to do once the queue is empty.
    pub when_finished: WhenFinished,
    /// Bring the window forward when the browser hands over a job.
    pub raise_on_capture: bool,
    /// Confirm before cancelling a running download.
    pub confirm_cancel: bool,
    /// Override the download directory. Empty means use the XDG one.
    pub download_dir: String,
    /// The page shown at startup, so Snatch reopens where you left it.
    pub last_page: String,
    /// Whether the sidebar drawer is open. Remembered across restarts, and
    /// never closed automatically.
    pub sidebar_open: bool,
}

impl Default for InterfaceSettings {
    fn default() -> Self {
        Self {
            notify_on_finish: true,
            watch_clipboard: false,
            when_finished: WhenFinished::default(),
            raise_on_capture: true,
            confirm_cancel: true,
            download_dir: String::new(),
            last_page: "downloads".to_owned(),
            sidebar_open: true,
        }
    }
}

/// What to do once nothing is left to download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WhenFinished {
    #[default]
    Nothing,
    /// Close Snatch.
    Quit,
    /// Suspend the machine through logind.
    Suspend,
    /// Power the machine off through logind.
    PowerOff,
}

impl WhenFinished {
    pub const ALL: [WhenFinished; 4] = [
        WhenFinished::Nothing,
        WhenFinished::Quit,
        WhenFinished::Suspend,
        WhenFinished::PowerOff,
    ];

    pub fn label(self) -> &'static str {
        match self {
            WhenFinished::Nothing => "Stay open",
            WhenFinished::Quit => "Quit Snatch",
            WhenFinished::Suspend => "Suspend the computer",
            WhenFinished::PowerOff => "Shut the computer down",
        }
    }

    pub fn is_action(self) -> bool {
        self != WhenFinished::Nothing
    }
}

/// A daily window during which downloading is allowed.
///
/// Stored as `HH:MM` strings because that is what the user typed and what a
/// hand-edited file should contain. A window whose end is before its start
/// wraps past midnight, which is the common case for overnight downloading.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct ScheduleSettings {
    pub enabled: bool,
    pub start: String,
    pub stop: String,
}

impl Default for ScheduleSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            start: "01:00".to_owned(),
            stop: "08:00".to_owned(),
        }
    }
}

impl ScheduleSettings {
    /// Is `minute_of_day` inside the window?
    pub fn allows(&self, minute_of_day: u32) -> bool {
        if !self.enabled {
            return true;
        }
        let (Some(start), Some(stop)) = (parse_hhmm(&self.start), parse_hhmm(&self.stop)) else {
            // An unparseable window must not silently block every download.
            return true;
        };
        if start == stop {
            return true;
        }
        if start < stop {
            (start..stop).contains(&minute_of_day)
        } else {
            // Wraps past midnight: 22:00 to 06:00.
            minute_of_day >= start || minute_of_day < stop
        }
    }
}

pub(crate) fn local_minute() -> u32 {
    crate::gtk::glib::DateTime::now_local()
        .map(|now| (now.hour() * 60 + now.minute()) as u32)
        .unwrap_or_default()
}

/// Seconds since the Unix epoch.
pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

/// When the local clock will next read `target` minutes past midnight.
///
/// Takes the current time as both an epoch second and the local minute of day
/// it corresponds to, which keeps the arithmetic pure and testable while
/// leaving the timezone lookup to the caller — the UI already has glib's
/// local clock and this module deliberately does not depend on GTK.
///
/// A time that has already passed today means tomorrow, which is what a bare
/// `HH:MM` is understood to mean everywhere else.
///
/// The result is exact except across a daylight-saving change, where it can
/// be an hour out; a download start time is not worth a timezone database to
/// fix that.
pub fn next_occurrence(now_unix: i64, now_minute_of_day: u32, target_minute: u32) -> i64 {
    const DAY: i64 = 24 * 60 * 60;
    let now_minute = i64::from(now_minute_of_day.min(24 * 60));
    let target = i64::from(target_minute.min(24 * 60 - 1));
    let mut delta = (target - now_minute) * 60;
    if delta <= 0 {
        delta += DAY;
    }
    now_unix + delta
}

/// `HH:MM` for a Unix time, given the local offset the caller resolved.
pub fn format_local_hhmm(minute_of_day: u32) -> String {
    let minute_of_day = minute_of_day % (24 * 60);
    format!("{:02}:{:02}", minute_of_day / 60, minute_of_day % 60)
}

/// `HH:MM` to minutes since midnight.
pub fn parse_hhmm(value: &str) -> Option<u32> {
    let (hours, minutes) = value.trim().split_once(':')?;
    let hours: u32 = hours.trim().parse().ok()?;
    let minutes: u32 = minutes.trim().parse().ok()?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    Some(hours * 60 + minutes)
}

/// The external tools Snatch can install for itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct ToolSettings {
    /// Fetch a newer yt-dlp or gallery-dl once a week, without being asked.
    ///
    /// Sites change under these tools every few weeks, and a yt-dlp from a
    /// distribution package is routinely months behind: the usual shape of
    /// "video extraction stopped working" is nothing more than that.
    pub auto_update: bool,
    /// Unix time of the last completed check, so a week is measured from it.
    pub last_update_check: i64,
}

impl Default for ToolSettings {
    fn default() -> Self {
        Self {
            auto_update: true,
            last_update_check: 0,
        }
    }
}

/// Everything the user can configure.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct Settings {
    pub download: DownloadSettings,
    pub schedule: ScheduleSettings,
    pub torrent: TorrentSettings,
    pub media: MediaSettings,
    pub interface: InterfaceSettings,
    pub tools: ToolSettings,
}

impl Settings {
    /// Load, tolerating a missing or corrupt file.
    ///
    /// A broken settings file must never stop the application starting: the
    /// user would have no way to fix it from inside the app.
    pub fn load(path: &Path) -> Self {
        match std::fs::read(path) {
            Ok(bytes) => match serde_json::from_slice::<Settings>(&bytes) {
                Ok(settings) => settings.clamped(),
                Err(error) => {
                    log::warn!("ignoring malformed {}: {error}", path.display());
                    Settings::default()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Settings::default(),
            Err(error) => {
                log::warn!("could not read {}: {error}", path.display());
                Settings::default()
            }
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let parent = path.parent().context("the settings file has no parent")?;
        std::fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
        let bytes = serde_json::to_vec_pretty(self).context("could not encode settings")?;

        // Write and rename, so a crash cannot truncate the file. The scratch
        // name is unique per write: two saves in flight at once -- the page
        // switch and the drawer toggle both remember themselves -- used to
        // share one, and a rename racing a write left a truncated file that
        // the next launch silently replaced with the defaults.
        static SAVES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let temporary = path.with_extension(format!(
            "json.tmp.{}.{}",
            std::process::id(),
            SAVES.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::write(&temporary, &bytes)
            .with_context(|| format!("could not write {}", temporary.display()))?;
        std::fs::rename(&temporary, path)
            .with_context(|| format!("could not replace {}", path.display()))?;
        Ok(())
    }

    /// Force every value into a range the engines accept.
    ///
    /// A hand-edited file, or an old file from a version with different
    /// bounds, must not produce an aria2 command line it rejects.
    pub fn clamped(mut self) -> Self {
        let download = &mut self.download;
        // aria2 refuses more than 16 connections to one server.
        download.split = download.split.clamp(1, 64);
        download.connections_per_server = download.connections_per_server.clamp(1, 16);
        download.min_split_mib = download.min_split_mib.clamp(1, 1024);
        download.concurrent_downloads = download.concurrent_downloads.clamp(1, 50);
        download.retries = download.retries.min(60);
        download.retry_wait_seconds = download.retry_wait_seconds.min(600);
        // aria2 only accepts 0..=600 here.
        download.auto_save_interval = download.auto_save_interval.min(600);
        if download.user_agent.trim().is_empty() {
            download.user_agent = DownloadSettings::default().user_agent;
        }

        self.torrent.max_peers = self.torrent.max_peers.clamp(1, 1000);
        if !self.torrent.seed_ratio.is_finite() || self.torrent.seed_ratio < 0.0 {
            self.torrent.seed_ratio = 0.0;
        }

        self.media.audio_bitrate_kbps = self.media.audio_bitrate_kbps.clamp(64, 320);

        // A window Snatch cannot read would block downloading forever, so
        // fall back rather than keep an unusable value.
        let schedule = &mut self.schedule;
        if parse_hhmm(&schedule.start).is_none() {
            schedule.start = ScheduleSettings::default().start;
        }
        if parse_hhmm(&schedule.stop).is_none() {
            schedule.stop = ScheduleSettings::default().stop;
        }
        self
    }

    /// The download directory, or `None` to use the XDG one.
    ///
    /// A leading `~` means the home directory, because that is what anyone
    /// typing a path into a text field expects it to mean.
    pub fn download_dir_override(&self) -> Option<PathBuf> {
        let value = self.interface.download_dir.trim();
        if value.is_empty() {
            return None;
        }
        if let Some(rest) = value.strip_prefix('~')
            && (rest.is_empty() || rest.starts_with('/'))
            && let Some(home) = dirs::home_dir()
        {
            return Some(home.join(rest.trim_start_matches('/')));
        }
        Some(PathBuf::from(value))
    }

    /// aria2 command-line arguments that can only be set when it starts.
    pub fn aria2_spawn_args(&self) -> Vec<String> {
        let download = &self.download;
        vec![
            format!(
                "--max-concurrent-downloads={}",
                download.concurrent_downloads
            ),
            format!("--split={}", download.split),
            format!(
                "--max-connection-per-server={}",
                download.connections_per_server
            ),
            format!("--min-split-size={}M", download.min_split_mib),
            format!("--file-allocation={}", download.allocation.as_str()),
            format!("--max-tries={}", download.retries),
            format!("--retry-wait={}", download.retry_wait_seconds),
            // Not settings: these are floors, not preferences. aria2 waits a
            // full minute on both by default, so a connection that is cut
            // without being closed -- which is what a hostile network does --
            // holds one of the sixteen slots doing nothing for that minute
            // before the retry that would have worked.
            "--connect-timeout=15".to_owned(),
            "--timeout=30".to_owned(),
            // A CDN that answers 404 while it warms a cache is common enough
            // to be worth two more goes before the file is called missing.
            "--max-file-not-found=2".to_owned(),
            format!("--check-certificate={}", download.check_certificate),
            format!("--auto-save-interval={}", download.auto_save_interval),
            format!("--user-agent={}", download.user_agent),
            format!(
                "--max-overall-download-limit={}",
                kib_to_bytes(download.max_overall_down_kib)
            ),
            format!(
                "--max-download-limit={}",
                kib_to_bytes(download.max_per_download_kib)
            ),
            format!(
                "--max-overall-upload-limit={}",
                kib_to_bytes(self.torrent.max_upload_kib)
            ),
        ]
    }

    /// Options aria2 accepts through `changeGlobalOption` while running.
    ///
    /// Deliberately short: aria2 rejects the call outright if it contains an
    /// option that is not globally changeable, so a speculative extra entry
    /// would break every live update.
    pub fn aria2_live_options(&self) -> Vec<(String, String)> {
        vec![
            (
                "max-concurrent-downloads".to_owned(),
                self.download.concurrent_downloads.to_string(),
            ),
            (
                "max-overall-download-limit".to_owned(),
                kib_to_bytes(self.download.max_overall_down_kib),
            ),
            (
                "max-overall-upload-limit".to_owned(),
                kib_to_bytes(self.torrent.max_upload_kib),
            ),
        ]
    }

    /// Per-download options passed with every `addUri`.
    pub fn aria2_download_options(&self) -> Vec<(String, String)> {
        let download = &self.download;
        vec![
            ("split".to_owned(), download.split.to_string()),
            (
                "max-connection-per-server".to_owned(),
                download.connections_per_server.to_string(),
            ),
            (
                "min-split-size".to_owned(),
                format!("{}M", download.min_split_mib),
            ),
            (
                "max-download-limit".to_owned(),
                kib_to_bytes(download.max_per_download_kib),
            ),
        ]
    }
}

/// Check that a chosen download folder can actually be used, creating it if
/// it does not exist yet.
///
/// Typed into a text field, so it can be anything: relative (which would be
/// created wherever the process happened to start), a path through a regular
/// file, or somewhere this user cannot write. Any of those used to be saved
/// as-is and then fail `create_dir_all` on the next launch, which stopped the
/// application starting at all with no way to fix it from inside.
pub fn prepare_download_dir(path: &Path) -> Result<()> {
    if !path.is_absolute() {
        bail!("the download folder must be an absolute path");
    }
    std::fs::create_dir_all(path)
        .with_context(|| format!("could not create {}", path.display()))?;
    if !path.is_dir() {
        bail!("{} is not a directory", path.display());
    }
    let probe = path.join(format!(".snatch-write-check-{}", std::process::id()));
    std::fs::write(&probe, b"").with_context(|| format!("{} is not writable", path.display()))?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

/// The folder a file of this kind belongs in.
///
/// Names match what people expect from a download manager, and the sort is by
/// extension because that is all that is known before the transfer starts.
pub fn category_for(filename: &str) -> Option<&'static str> {
    let extension = filename.rsplit_once('.').map(|(_, ext)| ext)?;
    Some(match extension.to_ascii_lowercase().as_str() {
        "mp4" | "mkv" | "webm" | "avi" | "mov" | "flv" | "wmv" | "m4v" | "mpg" | "mpeg" | "ts"
        | "ogv" | "3gp" => "Video",
        "mp3" | "m4a" | "aac" | "flac" | "wav" | "ogg" | "opus" | "wma" | "aiff" | "mka" => "Music",
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "avif" | "jxl" | "svg" | "tif"
        | "tiff" | "heic" => "Images",
        "pdf" | "epub" | "mobi" | "azw3" | "doc" | "docx" | "odt" | "rtf" | "txt" | "xls"
        | "xlsx" | "ods" | "ppt" | "pptx" | "odp" | "djvu" | "cbz" | "cbr" => "Documents",
        "zip" | "rar" | "7z" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" => "Compressed",
        "deb" | "rpm" | "apk" | "dmg" | "exe" | "msi" | "appimage" | "snap" | "flatpak" | "iso"
        | "img" | "run" => "Programs",
        // An unknown type is left in the root rather than filed under a
        // guess: a wrong folder is worse than no folder.
        _ => return None,
    })
}

/// aria2 wants bytes per second; `0` means unlimited in both.
fn kib_to_bytes(kib: u64) -> String {
    kib.saturating_mul(1024).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_aggressively_segmented() {
        let settings = Settings::default();
        assert_eq!(settings.download.split, 16);
        assert_eq!(settings.download.connections_per_server, 16);
        assert_eq!(settings.download.engine, HttpEngine::Aria2);
        assert!(settings.download.check_certificate);
    }

    #[test]
    fn clamping_keeps_aria2_from_rejecting_the_command_line() {
        let mut settings = Settings::default();
        // aria2 refuses more than 16 connections per server and caps
        // auto-save-interval at 600; a hand-edited file must not break startup.
        settings.download.connections_per_server = 999;
        settings.download.auto_save_interval = 99_999;
        settings.download.split = 0;
        settings.download.concurrent_downloads = 0;
        settings.media.audio_bitrate_kbps = 5;
        settings.torrent.seed_ratio = f64::NAN;

        let settings = settings.clamped();
        assert_eq!(settings.download.connections_per_server, 16);
        assert_eq!(settings.download.auto_save_interval, 600);
        assert_eq!(settings.download.split, 1);
        assert_eq!(settings.download.concurrent_downloads, 1);
        assert_eq!(settings.media.audio_bitrate_kbps, 64);
        assert_eq!(settings.torrent.seed_ratio, 0.0);
    }

    #[test]
    fn an_empty_user_agent_falls_back_rather_than_sending_nothing() {
        let mut settings = Settings::default();
        settings.download.user_agent = "   ".to_owned();
        assert!(!settings.clamped().download.user_agent.trim().is_empty());
    }

    #[test]
    fn speed_limits_convert_to_the_bytes_aria2_expects() {
        let mut settings = Settings::default();
        settings.download.max_overall_down_kib = 500;
        let args = settings.aria2_spawn_args();
        assert!(
            args.contains(&"--max-overall-download-limit=512000".to_owned()),
            "{args:?}"
        );
        // Zero must stay zero: aria2 reads that as unlimited.
        assert!(
            args.contains(&"--max-download-limit=0".to_owned()),
            "{args:?}"
        );
    }

    #[test]
    fn live_options_only_list_what_aria2_accepts_globally() {
        // aria2 rejects the whole changeGlobalOption call if any key is not
        // globally changeable, so this list must stay conservative.
        let allowed = [
            "max-concurrent-downloads",
            "max-overall-download-limit",
            "max-overall-upload-limit",
        ];
        for (key, _) in Settings::default().aria2_live_options() {
            assert!(
                allowed.contains(&key.as_str()),
                "{key} is not globally changeable"
            );
        }
    }

    #[test]
    fn per_download_options_carry_the_segmenting() {
        let options = Settings::default().aria2_download_options();
        let split = options
            .iter()
            .find(|(key, _)| key == "split")
            .map(|(_, value)| value.clone());
        assert_eq!(split.as_deref(), Some("16"));
    }

    #[test]
    fn disabling_the_control_file_is_expressible() {
        let mut settings = Settings::default();
        // 0 stops aria2 writing a .aria2 file during the download.
        settings.download.auto_save_interval = 0;
        assert!(
            settings
                .aria2_spawn_args()
                .contains(&"--auto-save-interval=0".to_owned())
        );
    }

    #[test]
    fn a_corrupt_file_falls_back_to_defaults() {
        let path = std::env::temp_dir().join("snatch-settings-corrupt.json");
        std::fs::write(&path, b"{not json").expect("write");
        assert_eq!(Settings::load(&path), Settings::default());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn settings_round_trip_through_disk() {
        let path = std::env::temp_dir().join("snatch-settings-roundtrip.json");
        let _ = std::fs::remove_file(&path);

        let mut settings = Settings::default();
        settings.download.split = 8;
        settings.download.engine = HttpEngine::Wget;
        settings.interface.download_dir = "/tmp/somewhere".to_owned();
        settings.save(&path).expect("save works");

        let loaded = Settings::load(&path);
        assert_eq!(loaded.download.split, 8);
        assert_eq!(loaded.download.engine, HttpEngine::Wget);
        assert_eq!(
            loaded.download_dir_override(),
            Some(PathBuf::from("/tmp/somewhere"))
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_partial_file_keeps_defaults_for_absent_keys() {
        // Forward compatibility: an old settings file must still load.
        let path = std::env::temp_dir().join("snatch-settings-partial.json");
        std::fs::write(&path, br#"{"download":{"split":4}}"#).expect("write");
        let loaded = Settings::load(&path);
        assert_eq!(loaded.download.split, 4);
        assert_eq!(
            loaded.download.connections_per_server,
            DownloadSettings::default().connections_per_server
        );
        assert_eq!(loaded.torrent, TorrentSettings::default());
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod category_tests {
    use super::*;

    #[test]
    fn files_are_sorted_the_way_people_expect() {
        assert_eq!(category_for("movie.mkv"), Some("Video"));
        assert_eq!(category_for("Song.FLAC"), Some("Music"));
        assert_eq!(category_for("photo.jpeg"), Some("Images"));
        assert_eq!(category_for("manual.pdf"), Some("Documents"));
        assert_eq!(category_for("release.tar.gz"), Some("Compressed"));
        assert_eq!(category_for("app.AppImage"), Some("Programs"));
        assert_eq!(category_for("ubuntu-24.04.iso"), Some("Programs"));
    }

    #[test]
    fn an_unknown_type_is_left_in_the_root() {
        // A wrong folder is worse than no folder: the user cannot find it.
        assert_eq!(category_for("data.qqq"), None);
        assert_eq!(category_for("no-extension"), None);
        assert_eq!(category_for(""), None);
    }
}

#[cfg(test)]
mod schedule_tests {
    use super::*;

    fn window(start: &str, stop: &str) -> ScheduleSettings {
        ScheduleSettings {
            enabled: true,
            start: start.to_owned(),
            stop: stop.to_owned(),
        }
    }

    #[test]
    fn a_disabled_schedule_never_blocks() {
        let mut schedule = window("01:00", "02:00");
        schedule.enabled = false;
        for minute in [0, 90, 720, 1439] {
            assert!(schedule.allows(minute));
        }
    }

    #[test]
    fn a_daytime_window_is_inclusive_of_its_start() {
        let schedule = window("09:00", "17:00");
        assert!(!schedule.allows(8 * 60 + 59));
        assert!(schedule.allows(9 * 60));
        assert!(schedule.allows(16 * 60 + 59));
        // The stop minute itself is outside: 17:00 means "stop at 17:00".
        assert!(!schedule.allows(17 * 60));
    }

    #[test]
    fn an_overnight_window_wraps_past_midnight() {
        // The common case: download while everyone is asleep.
        let schedule = window("22:00", "06:00");
        assert!(schedule.allows(23 * 60));
        assert!(schedule.allows(0));
        assert!(schedule.allows(5 * 60 + 59));
        assert!(!schedule.allows(6 * 60));
        assert!(!schedule.allows(12 * 60));
    }

    #[test]
    fn an_unreadable_window_allows_everything() {
        // Better to download at the wrong time than to block forever with no
        // way for the user to tell why.
        let schedule = window("nonsense", "06:00");
        assert!(schedule.allows(12 * 60));
        // Equal bounds mean the whole day, not zero minutes.
        assert!(window("03:00", "03:00").allows(15 * 60));
    }

    #[test]
    fn a_time_still_to_come_today_means_today() {
        // 14:00 now, asked for 18:00: four hours away.
        let now = 1_700_000_000;
        let at = next_occurrence(now, 14 * 60, 18 * 60);
        assert_eq!(at - now, 4 * 60 * 60);
    }

    #[test]
    fn a_time_already_past_means_tomorrow() {
        // 14:00 now, asked for 09:00: nineteen hours away, not minus five.
        let now = 1_700_000_000;
        let at = next_occurrence(now, 14 * 60, 9 * 60);
        assert_eq!(at - now, 19 * 60 * 60);
        assert!(at > now, "a scheduled start must never be in the past");
    }

    #[test]
    fn the_current_minute_means_this_time_tomorrow() {
        // Asking for the minute it already is means a whole day, not zero:
        // "start at 14:00" typed at 14:00 should not fire instantly.
        let now = 1_700_000_000;
        assert_eq!(next_occurrence(now, 14 * 60, 14 * 60) - now, 24 * 60 * 60);
    }

    #[test]
    fn midnight_wraps_forward() {
        // 23:30 now, asked for 00:30: half an hour away, across midnight.
        let now = 1_700_000_000;
        assert_eq!(next_occurrence(now, 23 * 60 + 30, 30) - now, 60 * 60);
    }

    #[test]
    fn a_minute_of_day_formats_back() {
        assert_eq!(format_local_hhmm(0), "00:00");
        assert_eq!(format_local_hhmm(9 * 60 + 5), "09:05");
        assert_eq!(format_local_hhmm(23 * 60 + 59), "23:59");
    }

    #[test]
    fn times_parse_and_reject_sensibly() {
        assert_eq!(parse_hhmm("00:00"), Some(0));
        assert_eq!(parse_hhmm(" 23:59 "), Some(23 * 60 + 59));
        assert_eq!(parse_hhmm("24:00"), None);
        assert_eq!(parse_hhmm("12:60"), None);
        assert_eq!(parse_hhmm("12"), None);
        assert_eq!(parse_hhmm(""), None);
    }

    #[test]
    fn a_broken_schedule_is_repaired_on_load() {
        let mut settings = Settings::default();
        settings.schedule.start = "99:99".to_owned();
        let settings = settings.clamped();
        assert_eq!(settings.schedule.start, ScheduleSettings::default().start);
    }
}

#[cfg(test)]
mod download_dir_tests {
    use super::*;

    #[test]
    fn a_relative_folder_is_refused() {
        // Saved as-is, this was created relative to wherever the process
        // started and then stopped the next launch dead.
        assert!(prepare_download_dir(Path::new("downloads")).is_err());
    }

    #[test]
    fn a_folder_through_a_file_is_refused() {
        let file = std::env::temp_dir().join(format!("snatch-dir-check-{}", std::process::id()));
        std::fs::write(&file, b"").expect("write");
        assert!(prepare_download_dir(&file.join("inside")).is_err());
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn a_usable_folder_is_created_and_accepted() {
        let dir = std::env::temp_dir().join(format!("snatch-dir-ok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        prepare_download_dir(&dir).expect("usable");
        assert!(dir.is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tilde_means_home() {
        let mut settings = Settings::default();
        settings.interface.download_dir = "~/Films".to_owned();
        let home = dirs::home_dir().expect("a home");
        assert_eq!(settings.download_dir_override(), Some(home.join("Films")));
    }
}
