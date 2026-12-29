//! An alternative HTTP engine built on Wget2.
//!
//! This is not a fallback for a missing aria2 so much as a second opinion.
//! Wget2 is genuinely multithreaded — `--max-threads` with `--chunk-size`
//! fetches a file in parallel ranges the way aria2 does — and some servers
//! behave better with its request pattern than with aria2's.
//!
//! **Progress is measured from the file on disk, not from wget's output.**
//! Wget2 draws an ANSI progress bar with cursor-save, cursor-up and
//! erase-to-end sequences interleaved mid-line; parsing it is fragile and
//! breaks whenever the bar layout changes. The size of the output file is
//! unambiguous, costs one `stat` per tick, and is correct even when wget is
//! writing several chunks at once. The total comes from a `HEAD` beforehand.
//!
//! Classic wget 1.x has none of the threading flags, so the engine detects
//! which is installed and degrades to a single stream rather than passing
//! arguments that would abort the download.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::network::{Engine, ProxyManager};
use crate::settings::{Settings, local_minute, next_occurrence, now_unix, parse_hhmm};
use crate::types::DownloadRequest;

/// How often the on-disk size is sampled.
const POLL: Duration = Duration::from_millis(500);

/// Keep what wget prints on one stream, for a failure message.
async fn collect_output<R>(stream: R, into: Arc<Mutex<Vec<String>>>)
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut lines = BufReader::new(stream).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let line = line.trim().to_owned();
        if line.is_empty() {
            continue;
        }
        log::debug!(target: "wget", "{line}");
        let mut held = into.lock().unwrap_or_else(|poison| poison.into_inner());
        if held.len() < 20 {
            held.push(line);
        }
    }
}

/// The host a `.netrc` entry keys on: no userinfo, no port.
fn host_from_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url.trim()).ok()?;
    parsed.host_str().map(str::to_ascii_lowercase)
}

/// The digest a request asks the finished file to be checked against.
///
/// Read before anything is fetched, and an unreadable one is dropped with a
/// warning -- the same as the aria2 path. It used to be parsed only after
/// the transfer, and a parse failure was treated like a mismatch: the whole
/// file was downloaded and then deleted over an optional field a web page
/// controls.
fn requested_checksum(request: &DownloadRequest) -> Option<crate::checksum::Checksum> {
    let text = request.checksum.as_deref().map(str::trim)?;
    if text.is_empty() {
        return None;
    }
    let parsed = crate::checksum::parse(text);
    if parsed.is_none() {
        log::warn!("ignoring '{text}': not a checksum in any recognised form");
    }
    parsed
}

/// A short-lived `.netrc` holding one machine's credentials.
///
/// wget takes `--user` and `--password` on the command line, where any user on
/// the machine can read them out of `ps`. A netrc file readable only by its
/// owner does not have that problem, so the password goes there instead and
/// the file is removed as soon as the download ends.
#[derive(Debug)]
struct NetrcFile(PathBuf);

/// One netrc token, always quoted.
///
/// Wget2's parser takes a double-quoted value with `\` and `"` backslash
/// escaped — verified against wget2 2.2.1 rather than assumed. Quoting
/// unconditionally is what makes a password containing a space work at all:
/// unquoted, the parser stops at the space and the rest becomes stray tokens
/// that a crafted value could turn into a second `machine` entry.
fn quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for character in value.chars() {
        if character == '\\' || character == '"' {
            out.push('\\');
        }
        out.push(character);
    }
    out.push('"');
    out
}

impl NetrcFile {
    fn create(job_id: i64, host: &str, user: &str, password: &str) -> Result<Self> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;

        let path = crate::paths::data_dir()?.join(format!("netrc-{job_id}"));
        // Stale file from a previous run that died before its cleanup.
        let _ = std::fs::remove_file(&path);
        // A line break would end the entry and let the rest of the value be
        // read as a second `machine` block for a host we never intended.
        // Nothing legitimate needs one, so refuse rather than mangle.
        if [host, user, password]
            .iter()
            .any(|value| value.contains(['\r', '\n']))
        {
            bail!("credentials cannot contain a line break");
        }

        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("could not create {}", path.display()))?;
        writeln!(
            file,
            "machine {} login {} password {}",
            quote(host),
            quote(user),
            quote(password)
        )
        .context("could not write the credentials file")?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for NetrcFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub fn wget_binary() -> String {
    std::env::var("SNATCH_WGET")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "wget".to_owned())
}

/// Which wget is installed. They take different flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavour {
    /// Wget2: supports `--max-threads` and `--chunk-size`.
    Wget2,
    /// Classic wget 1.x: single stream only.
    Legacy,
}

/// Ask wget which it is. `None` when it is not installed.
pub async fn detect() -> Option<Flavour> {
    let output = tokio::time::timeout(
        Duration::from_secs(10),
        Command::new(wget_binary())
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;

    let banner = String::from_utf8_lossy(&output.stdout);
    let first = banner.lines().next()?;
    // "GNU Wget2 2.2.1 - multithreaded metalink/file/website downloader"
    Some(if first.contains("Wget2") {
        Flavour::Wget2
    } else {
        Flavour::Legacy
    })
}

#[derive(Debug, Clone)]
pub enum WgetEvent {
    /// The download is holding until its own start time; a visible job that
    /// can be cancelled, like a scheduled recording.
    Waiting {
        job_id: i64,
        name: String,
        start_at: i64,
    },
    Started {
        job_id: i64,
        name: String,
        total: Option<u64>,
    },
    Progress {
        job_id: i64,
        downloaded: u64,
        total: Option<u64>,
        bytes_per_second: u64,
    },
    Finished {
        job_id: i64,
        path: PathBuf,
    },
    Failed {
        job_id: i64,
        error: String,
    },
}

/// Runs and tracks wget downloads.
pub struct WgetEngine {
    download_dir: PathBuf,
    settings: Arc<RwLock<Settings>>,
    jobs: Mutex<HashMap<i64, JoinHandle<()>>>,
    next_id: std::sync::atomic::AtomicI64,
}

impl WgetEngine {
    pub fn new(download_dir: PathBuf, settings: Arc<RwLock<Settings>>) -> Arc<Self> {
        Arc::new(Self {
            download_dir,
            settings,
            jobs: Mutex::new(HashMap::new()),
            next_id: std::sync::atomic::AtomicI64::new(1),
        })
    }

    fn jobs(&self) -> std::sync::MutexGuard<'_, HashMap<i64, JoinHandle<()>>> {
        self.jobs
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    pub fn begin_shutdown(&self) {
        for task in self.jobs().values() {
            task.abort();
        }
    }

    pub fn running_count(&self) -> usize {
        self.jobs()
            .values()
            .filter(|task| !task.is_finished())
            .count()
    }

    /// Abort a job. `kill_on_drop` turns the abort into a killed subprocess,
    /// and whatever it had written so far is removed with it.
    pub fn cancel(&self, job_id: i64) {
        if let Some(task) = self.jobs().remove(&job_id) {
            task.abort();
            log::info!("cancelled wget job {job_id}");
        }
    }

    /// Queue a download and return its id immediately.
    pub fn start(
        self: &Arc<Self>,
        request: DownloadRequest,
        settings: Settings,
        proxies: Arc<ProxyManager>,
        events: mpsc::Sender<WgetEvent>,
    ) -> Result<i64> {
        request.validate()?;
        let job_id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let engine = Arc::clone(self);
        let mut jobs = self.jobs();
        let task = tokio::spawn(async move {
            match engine
                .run(job_id, &request, &settings, proxies.as_ref(), &events)
                .await
            {
                Ok(path) => {
                    let _ = events.send(WgetEvent::Finished { job_id, path }).await;
                }
                Err(error) => {
                    log::warn!("wget job {job_id} failed: {error:#}");
                    let _ = events
                        .send(WgetEvent::Failed {
                            job_id,
                            error: format!("{error:#}"),
                        })
                        .await;
                }
            }
            engine.jobs().remove(&job_id);
        });

        jobs.insert(job_id, task);
        Ok(job_id)
    }

    fn window_opens_at(&self, now: i64) -> Option<i64> {
        let schedule = &self
            .settings
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .schedule;
        let minute = local_minute();
        if schedule.allows(minute) {
            return None;
        }
        parse_hhmm(&schedule.start)
            .map(|opening| next_occurrence(now - now.rem_euclid(60), minute, opening))
    }

    async fn wait_for_window(
        &self,
        job_id: i64,
        name: &str,
        start_at: Option<i64>,
        events: &mpsc::Sender<WgetEvent>,
    ) {
        let mut reported = None;
        loop {
            let now = now_unix();
            let opens_at = self.window_opens_at(now).max(start_at);
            let Some(start_at) = opens_at.filter(|time| *time > now) else {
                return;
            };
            if reported != Some(start_at) {
                let _ = events
                    .send(WgetEvent::Waiting {
                        job_id,
                        name: name.to_owned(),
                        start_at,
                    })
                    .await;
                reported = Some(start_at);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn run(
        &self,
        job_id: i64,
        request: &DownloadRequest,
        settings: &Settings,
        proxies: &ProxyManager,
        events: &mpsc::Sender<WgetEvent>,
    ) -> Result<PathBuf> {
        let flavour = detect()
            .await
            .context("wget was not found in PATH; install the 'wget' package")?;

        std::fs::create_dir_all(&self.download_dir)
            .with_context(|| format!("could not create {}", self.download_dir.display()))?;

        let name = request
            .sanitized_filename()
            .or_else(|| crate::types::name_from_url(&request.url))
            .unwrap_or_else(|| "download".to_owned());
        self.wait_for_window(job_id, &name, request.start_at, events)
            .await;

        let staging = crate::output::stage(&self.download_dir)?;
        let target = staging.path().join("download");

        // wget cannot report a total for a file it has not started, and the
        // on-disk size means nothing without one, so ask the server first.
        let task_key = format!("wget:{job_id}");
        // `Engine::Wget`, not `Http`: wget speaks HTTP proxies only, and a
        // SOCKS address handed to it failed with an opaque handshake error
        // after the HEAD probe (which can speak SOCKS) had succeeded.
        let proxy = proxies
            .resolve_for(&task_key, Engine::Wget)
            .context("the download cannot use the configured proxy")?;
        let total = head_length(&request.url, proxies, proxy.as_ref()).await;

        let mut command = Command::new(wget_binary());
        command
            .arg("--continue")
            // The bar is unparseable, and we do not parse it.
            .arg("--progress=none")
            .arg("--tries")
            .arg(settings.download.retries.max(1).to_string())
            // The browser's own user agent when the hand-off carried one: a
            // cookie such as Cloudflare's clearance is bound to the agent that
            // earned it, and presenting a different one gets a 403 on a site
            // the aria2 engine fetches fine.
            .arg("--user-agent")
            .arg(
                request
                    .user_agent
                    .as_deref()
                    .map(sanitise_header)
                    .filter(|agent| !agent.trim().is_empty())
                    .unwrap_or_else(|| settings.download.user_agent.clone()),
            )
            .arg("-O")
            .arg(&target);

        if flavour == Flavour::Wget2 {
            // The whole reason to offer wget as an engine.
            command
                .arg("--max-threads")
                .arg(settings.download.split.clamp(1, 64).to_string())
                .arg(format!(
                    "--chunk-size={}M",
                    settings.download.min_split_mib.max(1)
                ));
        } else {
            log::info!("classic wget detected; downloading in a single stream");
        }

        if !settings.download.check_certificate {
            command.arg("--no-check-certificate");
        }
        if settings.download.max_per_download_kib > 0 {
            command
                .arg("--limit-rate")
                .arg(format!("{}k", settings.download.max_per_download_kib));
        }
        if let Some(referer) = request
            .referer
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
        {
            command.arg("--referer").arg(sanitise_header(referer));
        }
        if let Some(cookies) = request
            .cookies
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
        {
            command
                .arg("--header")
                .arg(format!("Cookie: {}", sanitise_header(cookies)));
        }
        // Everything else the page's player sent, for a site that checks.
        for (name, value) in request.extra_headers() {
            command
                .arg("--header")
                .arg(format!("{name}: {}", sanitise_header(&value)));
        }
        if let Some(proxy) = &proxy {
            // wget reads proxies from the environment.
            command.env("http_proxy", proxy.url());
            command.env("https_proxy", proxy.url());
        }

        // Bound, not discarded: dropping it deletes the file, so it has to
        // outlive the child process.
        let _netrc = match request.credentials() {
            Some((user, password)) => match host_from_url(&request.url) {
                Some(host) if flavour == Flavour::Wget2 => {
                    let file = NetrcFile::create(job_id, &host, &user, &password)?;
                    command.arg("--netrc").arg("--netrc-file").arg(file.path());
                    Some(file)
                }
                Some(_) => {
                    // Classic wget has no --netrc-file, so there is nowhere to
                    // put the password except argv. Say so rather than doing
                    // it silently.
                    log::warn!(
                        "classic wget cannot read a private credentials file; \
                         the password will be visible in the process list"
                    );
                    command
                        .arg("--user")
                        .arg(&user)
                        .arg("--password")
                        .arg(&password);
                    None
                }
                None => bail!("the URL has no host to authenticate against"),
            },
            None => None,
        };

        command
            .arg("--")
            .arg(request.url.trim())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let _ = events
            .send(WgetEvent::Started {
                job_id,
                name: name.clone(),
                total,
            })
            .await;

        // The size probe or process preparation can straddle the closing minute.
        self.wait_for_window(job_id, &name, request.start_at, events)
            .await;

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                bail!("wget was not found in PATH; install the 'wget' package");
            }
            Err(error) => return Err(error).context("could not start wget"),
        };

        // Collect what wget says so a failure can explain itself, without
        // parsing any of it for progress.
        //
        // Both streams: Wget2 writes everything to stdout and leaves stderr
        // empty, while classic wget does the opposite. Reading only stderr
        // meant every Wget2 failure was reported with no reason attached.
        let stdout = child.stdout.take().context("wget produced no stdout")?;
        let stderr = child.stderr.take().context("wget produced no stderr")?;
        let diagnostics = Arc::new(Mutex::new(Vec::<String>::new()));
        tokio::spawn({
            let out = Arc::clone(&diagnostics);
            let err = Arc::clone(&diagnostics);
            async move {
                tokio::join!(collect_output(stdout, out), collect_output(stderr, err));
            }
        });

        // Watch the file grow rather than wget's terminal output.
        let mut ticker = tokio::time::interval(POLL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last = (Instant::now(), 0u64);
        let mut paused = false;

        let status = loop {
            tokio::select! {
                biased;
                finished = child.wait() => {
                    break finished.context("could not wait for wget to exit")?;
                }
                _ = ticker.tick() => {
                    let should_pause = self.window_opens_at(now_unix()).is_some();
                    if paused != should_pause {
                        set_transfer_paused(&child, should_pause)?;
                        paused = should_pause;
                    }
                    let downloaded = tokio::fs::metadata(&target)
                        .await
                        .map(|meta| meta.len())
                        .unwrap_or(0);
                    let now = Instant::now();
                    let elapsed = now.duration_since(last.0).as_secs_f64();
                    let speed = if elapsed > 0.0 {
                        ((downloaded.saturating_sub(last.1)) as f64 / elapsed) as u64
                    } else {
                        0
                    };
                    last = (now, downloaded);
                    let _ = events
                        .try_send(WgetEvent::Progress { job_id, downloaded, total, bytes_per_second: speed });
                }
            }
        };

        if !status.success() {
            let code = status
                .code()
                .map(|code| code.to_string())
                .unwrap_or_else(|| "a signal".to_owned());
            let detail = {
                let held = diagnostics
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                held.join("; ")
            };
            if detail.is_empty() {
                bail!("wget exited with {code}");
            }
            bail!("wget exited with {code}: {detail}");
        }

        if let Some(expected) = requested_checksum(request) {
            crate::checksum::verify_file(&target, &expected).await?;
        }
        crate::output::publish(&target, &self.download_dir.join(name))
    }
}

fn set_transfer_paused(child: &tokio::process::Child, paused: bool) -> Result<()> {
    let Some(pid) = child.id() else {
        return Ok(());
    };
    let pid = libc::pid_t::try_from(pid).context("invalid wget process ID")?;
    let signal = if paused { libc::SIGSTOP } else { libc::SIGCONT };
    // SAFETY: the child is still owned here and cannot be reaped by another
    // task. A positive PID targets only this Wget process and its threads.
    if unsafe { libc::kill(pid, signal) } == -1 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error).context("could not apply the download window to wget");
        }
    }
    Ok(())
}

/// Ask the server how big the file is, so progress has a denominator.
async fn head_length(
    url: &str,
    proxies: &ProxyManager,
    proxy: Option<&crate::network::ProxyEndpoint>,
) -> Option<u64> {
    let client = proxies.client(proxy).ok()?;
    let response = tokio::time::timeout(Duration::from_secs(15), client.head(url).send())
        .await
        .ok()?
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    // A HEAD reply has no body, so the header is the only source of truth.
    response
        .headers()
        .get(wreq::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|length| *length > 0)
}

/// Strip control characters so a hostile page cannot inject a header.
fn sanitise_header(value: &str) -> String {
    value.chars().filter(|c| !c.is_control()).collect()
}

#[cfg(test)]
mod tests {

    #[tokio::test]
    async fn closing_and_opening_the_window_stops_and_continues_a_child() {
        async fn wait_for_state(pid: u32, stopped: bool) {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
                    let state = status
                        .lines()
                        .find_map(|line| line.strip_prefix("State:"))
                        .and_then(|state| state.split_whitespace().next());
                    if state.is_some_and(|state| (state == "T") == stopped) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the child reached the requested schedule state");
        }

        let mut child = Command::new("sleep")
            .arg("10")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        set_transfer_paused(&child, true).unwrap();
        wait_for_state(pid, true).await;
        set_transfer_paused(&child, false).unwrap();
        wait_for_state(pid, false).await;
        child.kill().await.unwrap();
    }
    use super::*;

    #[test]
    fn header_values_cannot_carry_a_line_break() {
        assert_eq!(sanitise_header("a=b\r\nX-Evil: 1"), "a=bX-Evil: 1");
        assert_eq!(sanitise_header("plain"), "plain");
    }

    #[test]
    fn netrc_keys_on_the_bare_host() {
        // Port and userinfo must not reach the netrc entry: it matches on
        // neither, so leaving them in would silently stop it applying.
        assert_eq!(
            host_from_url("https://files.example.com:8443/a/b.iso").as_deref(),
            Some("files.example.com")
        );
        assert_eq!(
            host_from_url("ftp://someone@ftp.example.com/pub/f").as_deref(),
            Some("ftp.example.com")
        );
        assert_eq!(
            host_from_url("https://EXAMPLE.com/f").as_deref(),
            Some("example.com")
        );
        assert_eq!(host_from_url("not a url").as_deref(), None);
    }

    #[test]
    fn the_credentials_file_is_private_and_removed() {
        use std::os::unix::fs::PermissionsExt;

        let path = {
            let netrc = NetrcFile::create(987_654, "example.com", "alice", "s3cret")
                .expect("the credentials file is created");
            let path = netrc.path().to_path_buf();

            let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
            // Nobody but the owner: this is the whole point of the file.
            assert_eq!(mode & 0o077, 0, "mode was {:o}", mode);

            let body = std::fs::read_to_string(&path).expect("read");
            assert_eq!(
                body.trim(),
                r#"machine "example.com" login "alice" password "s3cret""#
            );
            path
        };

        // Dropping it takes the password off disk.
        assert!(!path.exists(), "the credentials file outlived its guard");
    }

    #[test]
    fn a_password_may_contain_spaces_quotes_and_backslashes() {
        // Quoting is what makes these work; the escapes match what wget2
        // 2.2.1 actually accepts.
        assert_eq!(quote("pa ss word"), r#""pa ss word""#);
        assert_eq!(quote(r#"pa"ss"#), r#""pa\"ss""#);
        assert_eq!(quote(r"pa\ss"), r#""pa\\ss""#);
        assert_eq!(quote("simple"), r#""simple""#);
    }

    #[test]
    fn a_crafted_password_cannot_forge_a_second_entry() {
        // Quoted and escaped, the whole value stays one token, so the
        // injected keywords are read as part of the password.
        let netrc = NetrcFile::create(
            987_655,
            "example.com",
            "alice",
            r#"x" machine evil.test login root password "hunter2"#,
        )
        .expect("created");
        let body = std::fs::read_to_string(netrc.path()).expect("read");
        // The quote that would have closed the value is escaped, so the
        // injected keywords stay inside the password and no second `machine`
        // entry exists.
        assert_eq!(
            body.trim(),
            r#"machine "example.com" login "alice" password "x\" machine evil.test login root password \"hunter2""#
        );
        assert_eq!(body.lines().count(), 1, "got: {body:?}");
    }

    #[test]
    fn a_line_break_in_a_credential_is_refused() {
        // The one thing quoting cannot contain.
        let error = NetrcFile::create(987_656, "example.com", "alice", "a\nmachine evil.test")
            .expect_err("a line break must be refused");
        assert!(error.to_string().contains("line break"), "got: {error}");
    }
}
