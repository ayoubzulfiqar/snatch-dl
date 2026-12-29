//! The Unix domain socket server that `snatch-nmh` talks to.
//!
//! Protocol: one JSON object per line in, one JSON object per line out. Line
//! framing keeps the host trivial and makes the socket usable from a shell:
//!
//! ```text
//! printf '{"url":"https://example.com/f.iso"}\n' | nc -U ~/.local/share/snatch-dl/snatch.sock
//! ```

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use async_channel::Sender;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::time::{sleep, timeout};

use crate::backend::Backend;
use crate::gallery::{GalleryConfig, destination_for};
use crate::types::{DownloadRequest, IpcResponse, JobKind, UiEvent};

/// A hand-off is a URL plus a cookie header; 256 KiB is generous.
const MAX_REQUEST_BYTES: u64 = 256 * 1024;
const MAX_CLIENTS: usize = 16;
/// A client that cannot send its one line in this long is broken or hostile.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// The longest any request may take to answer, as a backstop only.
///
/// Every slow step has a cap of its own -- yt-dlp 30s, streamlink 20s,
/// ffprobe 30s -- and a format listing can walk all three. The native host
/// waits 90 seconds for exactly that reason, so this is longer still: the
/// GUI must never be the one that gives up first. It used to be 45 seconds
/// around the whole exchange, which cut a slow page off mid-chain and turned
/// a recordable broadcast into "Snatch closed the connection without
/// answering".
const ANSWER_TIMEOUT: Duration = Duration::from_secs(120);

/// Bind the socket, clearing a stale file left behind by a crash.
///
/// This doubles as Snatch's cross-instance lock: if something is already
/// *listening*, we refuse to start rather than steal the path.
pub async fn bind(path: &Path) -> Result<UnixListener> {
    if path.exists() {
        match timeout(Duration::from_secs(2), UnixStream::connect(path)).await {
            Ok(Ok(_)) => bail!(
                "another Snatch instance is already listening on {}",
                path.display()
            ),
            _ => {
                log::info!("clearing stale socket at {}", path.display());
                std::fs::remove_file(path)
                    .with_context(|| format!("could not remove stale socket {}", path.display()))?;
            }
        }
    }

    let listener =
        UnixListener::bind(path).with_context(|| format!("could not bind {}", path.display()))?;

    // Owner-only: the socket queues downloads on this user's behalf.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("could not restrict permissions on {}", path.display()))?;

    log::info!("listening on {}", path.display());
    Ok(listener)
}

/// Accept hand-offs forever. Never returns under normal operation.
pub async fn serve(listener: UnixListener, backend: Backend, events: Sender<UiEvent>) {
    let capacity = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_CLIENTS));
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let Ok(permit) = capacity.clone().try_acquire_owned() else {
                    continue;
                };
                let backend = backend.clone();
                let events = events.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let outcome = timeout(ANSWER_TIMEOUT, handle(stream, backend, events))
                        .await
                        .unwrap_or_else(|_| Err(anyhow!("the request took too long to answer")));
                    if let Err(error) = outcome {
                        log::warn!("IPC client rejected: {error:#}");
                    }
                });
            }
            Err(error) => {
                log::error!("could not accept an IPC connection: {error}");
                sleep(Duration::from_millis(250)).await;
            }
        }
    }
}

async fn handle(stream: UnixStream, backend: Backend, events: Sender<UiEvent>) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half.take(MAX_REQUEST_BYTES));

    let mut line = String::new();
    let read = timeout(REQUEST_TIMEOUT, reader.read_line(&mut line))
        .await
        .map_err(|_| anyhow!("the client did not send a request in time"))?
        .context("could not read the IPC request")?;

    if read == 0 {
        // A bare connect-and-close: that is how `bind` probes for a live peer.
        return Ok(());
    }

    let outcome = if line.ends_with('\n') {
        accept_request(&line, &backend, &events).await
    } else {
        Err(anyhow!(
            "the IPC request was too large or missing its line terminator"
        ))
    };
    let response = match &outcome {
        Ok(response) => response.clone(),
        Err(error) => IpcResponse::rejected(format!("{error:#}")),
    };

    let mut bytes = serde_json::to_vec(&response).context("could not encode the IPC reply")?;
    bytes.push(b'\n');
    write_half
        .write_all(&bytes)
        .await
        .context("could not send the IPC reply")?;
    write_half
        .flush()
        .await
        .context("could not flush the IPC reply")?;

    outcome.map(drop)
}

/// Validate, hand to the right engine, and tell the UI about it.
///
/// The reply carries an engine-specific id — an aria2 GID, a torrent id or a
/// scrape batch id — which is echoed to the browser so the extension can
/// report it. A format listing answers with the list instead, having queued
/// nothing.
async fn accept_request(
    line: &str,
    backend: &Backend,
    events: &Sender<UiEvent>,
) -> Result<IpcResponse> {
    let request: DownloadRequest = serde_json::from_str(line.trim())
        .context("the request was not a valid Snatch download request")?;
    request.validate()?;

    let name = request.display_name();
    let kind = request.inferred_kind();

    // A listing is a question, not a job. Answer it and queue nothing: the
    // button on a video asks this before the user has picked a resolution, so
    // it must not put anything in the window.
    //
    // yt-dlp failing is not the end of the answer, it is the start of the
    // second half of it. It knows a few thousand sites; the web has rather
    // more, and the ones it does not know still have a player that fetched
    // something ffmpeg can read. So a failure here is logged and worked
    // around, never reported, and the reader only ever sees an error when
    // there was genuinely nothing on the page to offer.
    if kind == JobKind::Formats {
        let headers = stream_headers(&request);
        let refused =
            match crate::ytdlp::probe(&request.url, &headers, backend.proxies.as_ref()).await {
                Ok(probe) if !probe.formats.is_empty() => {
                    log::info!("listed {} formats for {name}", probe.formats.len());
                    return Ok(IpcResponse::listing(probe));
                }
                Ok(_) => anyhow!("yt-dlp found nothing downloadable on that page"),
                Err(error) => error,
            };

        log::info!("yt-dlp could not read {name} ({refused:#}); asking streamlink");
        // streamlink is the other way round from yt-dlp: it is built to work
        // out what a page is broadcasting *now*, which is exactly the case
        // yt-dlp is weakest on. Skipped in a moment when it is not installed
        // or does not know the site, and never reported -- the reader is not
        // told about a tool they do not have.
        match crate::streamlink::resolve(&request.url, &headers, backend.proxies.as_ref()).await {
            Ok(resolved) => {
                log::info!(
                    "streamlink's {} plugin found {} quality(ies) on {name}",
                    resolved.plugin.as_deref().unwrap_or("?"),
                    resolved.streams.len()
                );
                return Ok(IpcResponse::listing(broadcast_listing(resolved)));
            }
            Err(error) => log::info!("streamlink could not read {name} either: {error:#}"),
        }

        log::info!("trying what the page loaded for {name}");
        let probe = stream_listing(&request, backend.proxies.as_ref()).await?;
        if !probe.formats.is_empty() {
            log::info!(
                "found {} playable address(es) on {name}",
                probe.formats.len()
            );
            return Ok(IpcResponse::listing(probe));
        }
        return Err(refused);
    }

    // A sniff has nothing to queue either: it opens the picker in the window.
    if kind == JobKind::Sniff {
        events
            .send(UiEvent::SniffRequested {
                url: request.url.clone(),
                headers: stream_headers(&request),
            })
            .await
            .ok()
            .context("the window is not available to show the picker")?;
        return Ok(IpcResponse::accepted("sniff".to_owned()));
    }

    // Said plainly, and said early: the add-on and the app are installed
    // separately, so one can be newer than the other and the reader has no way
    // to know which. This is the only answer that helps.
    if kind == JobKind::Unknown {
        bail!(
            "this copy of Snatch is older than the browser add-on and does not know \
             how to do that yet; update Snatch"
        );
    }

    let id = match kind {
        JobKind::Stream => backend
            .video
            .clone()
            .start_stream(
                crate::stream::Recording::from_request(
                    &request,
                    crate::ytdlp::destination_for(&backend.download_dir),
                ),
                backend.proxies.clone(),
                backend.video_events.clone(),
            )
            .await?
            .to_string(),
        // Honour the configured engine here too: this is the path every
        // browser hand-off takes, so routing only the UI through the setting
        // would leave it looking broken. The same goes for "Verify downloads":
        // the window looked for a published digest before queueing and this
        // path did not, so the setting was silently off for every file that
        // arrived from the browser -- which is most of them.
        JobKind::Download => match backend.settings().download.engine {
            crate::settings::HttpEngine::Wget => backend
                .wget
                .clone()
                .start(
                    with_published_checksum(backend, &request).await,
                    backend.settings(),
                    backend.proxies.clone(),
                    backend.wget_events.clone(),
                )?
                .to_string(),
            crate::settings::HttpEngine::Aria2 => {
                let gid = backend
                    .aria2
                    .add_uri(&with_published_checksum(backend, &request).await)
                    .await?;
                // add_uri adds a scheduled download paused. Without the
                // matching database row nothing would ever start it, so this
                // path has to record it exactly as the UI does.
                if let Some(start_at) = request
                    .start_at
                    .filter(|start_at| *start_at > crate::settings::now_unix())
                    && let Err(error) = backend
                        .db
                        .schedule_start(gid.clone(), request.display_name(), start_at)
                        .await
                {
                    log::warn!("could not record a scheduled start: {error:#}");
                }
                gid
            }
        },
        JobKind::Magnet => {
            let engine = backend.torrents()?;
            engine.add_magnet(&request.url).await?.to_string()
        }
        JobKind::Video => {
            let destination = crate::ytdlp::destination_for(&backend.download_dir);
            let mut config = crate::ytdlp::VideoConfig::new(destination);
            // The resolution the user picked in the browser. Without one,
            // yt-dlp is left to choose, which is what every other entry point
            // does.
            config.format = request.format_id.clone();
            // The request the page's player made. A members-only video, a
            // signed CDN or a site that checks `Origin` refuses anything else.
            config.headers = stream_headers(&request);
            // What to fall back to if yt-dlp cannot do it after all. The probe
            // succeeded or the user would not be looking at a format list, but
            // extraction happens later and a site can refuse in between.
            config.fallbacks = downloadable(&request.files)
                .into_iter()
                .chain(request.streams.iter().cloned())
                .map(|url| {
                    let headers = candidate_headers(&request, &url);
                    (url, headers)
                })
                .collect();
            backend
                .video
                .clone()
                .start(
                    request.url.clone(),
                    config,
                    backend.proxies.clone(),
                    backend.video_events.clone(),
                )
                .await?
                .to_string()
        }
        // The early returns above handle these. Returning an error rather
        // than `unreachable!` keeps the no-panic rule intact even if the
        // guards above are ever refactored away.
        JobKind::Sniff => bail!("a sniff has nothing to queue"),
        JobKind::Formats => bail!("a format listing has nothing to queue"),
        JobKind::Unknown => bail!("this version of Snatch does not know that request"),
        JobKind::Scrape => {
            let base = backend.download_dir.join("Snatch Galleries");
            let config = GalleryConfig::new(destination_for(&base, &request.url));
            backend
                .gallery
                .clone()
                .start(
                    request.url.clone(),
                    config,
                    backend.proxies.clone(),
                    backend.gallery_events.clone(),
                )
                .await?
                .to_string()
        }
    };

    log::info!("queued {} '{name}' as {id}", kind.label());

    // A closed channel just means the window went away first.
    let _ = events.send(UiEvent::Added { name, kind }).await;
    Ok(IpcResponse::accepted(id))
}

/// The request with a published digest attached, when one can be found.
///
/// Left exactly as it was when the setting is off, the sender supplied a
/// checksum of its own, or nothing is published beside the file. The lookup
/// is capped by the backend, so a server that never answers cannot hold the
/// hand-off up for longer than the browser is prepared to wait.
async fn with_published_checksum(backend: &Backend, request: &DownloadRequest) -> DownloadRequest {
    let mut request = request.clone();
    if !backend.wants_checksum_lookup(&request) {
        return request;
    }
    let filename = request
        .sanitized_filename()
        .or_else(|| crate::types::name_from_url(&request.url))
        .unwrap_or_default();
    if let Some((checksum, source)) = backend.discover_checksum(&request.url, &filename).await {
        log::info!("verifying {filename} against {source}");
        request.checksum = Some(checksum.aria2_value());
    }
    request
}

/// Whether an address is a playlist, which only ffmpeg can follow.
///
/// A scheme ffmpeg alone speaks -- `rtmp:`, `rtsp:`, `srt:` -- counts too:
/// there is no file at the other end of one of those to download.
/// The addresses from a page that are worth downloading whole.
///
/// What the browser watched go past is not always a file: a page that streams
/// asks for its video a slice at a time, and each slice looks like a small
/// complete video to everything downstream. A slice of a file becomes the
/// file, and a piece of a stream is dropped -- the manifest already covers
/// those, and it arrives on the same request.
fn downloadable(urls: &[String]) -> Vec<String> {
    let mut kept: Vec<String> = Vec::with_capacity(urls.len());
    for url in urls {
        if crate::stream::is_fragment(url) {
            continue;
        }
        let whole = crate::stream::whole_file(url).unwrap_or_else(|| url.clone());
        if !kept.contains(&whole) {
            kept.push(whole);
        }
    }
    kept
}

fn is_playlist(url: &str) -> bool {
    let scheme = url
        .split_once("://")
        .map(|(scheme, _)| scheme.to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(scheme.as_str(), "http" | "https") {
        return true;
    }
    matches!(
        crate::stream::extension_of(url).as_deref(),
        Some("m3u8" | "m3u" | "mpd")
    )
}

/// The request headers a page's player would have sent. A manifest is very
/// often refused without them.
fn stream_headers(request: &DownloadRequest) -> crate::stream::Headers {
    crate::stream::Headers {
        referer: request.referer.clone(),
        user_agent: request.user_agent.clone(),
        cookies: request.cookies.clone(),
        extra: request.extra_headers(),
    }
}

fn candidate_headers(request: &DownloadRequest, url: &str) -> crate::stream::Headers {
    if request.url.trim() == url {
        return stream_headers(request);
    }
    let mut headers = crate::stream::Headers {
        referer: request
            .referer
            .as_deref()
            .and_then(|value| url::Url::parse(value).ok())
            .map(|value| value.origin().ascii_serialization())
            .filter(|origin| origin != "null"),
        user_agent: request.user_agent.clone(),
        ..Default::default()
    };
    if let Some(observed) = request.media_headers.get(url) {
        headers.cookies = observed.get("cookie").cloned();
        headers.extra = DownloadRequest::sanitize_headers(observed);
    }
    headers
}

/// Turn what streamlink resolved into picker rows.
///
/// Every one is a playlist to record, because that is what a broadcast is.
/// No size and no duration: it has not finished happening, so there is
/// nothing truthful to put there.
fn broadcast_listing(resolved: crate::streamlink::Resolved) -> crate::ytdlp::MediaProbe {
    use crate::ytdlp::{FormatSource, MediaFormat};

    let formats = resolved
        .streams
        .into_iter()
        .map(|stream| MediaFormat {
            id: String::new(),
            label: match (stream.height, stream.audio_only) {
                (_, true) => "Audio only".to_owned(),
                (Some(height), _) => format!("{height}p"),
                // `source` on Twitch, and whatever a plugin calls its one
                // quality. streamlink's own name beats inventing one.
                (None, _) => stream.name.clone(),
            },
            // Stopping a recording has to leave a playable file, and only
            // Matroska survives being cut off mid-write.
            ext: "mkv".to_owned(),
            size: None,
            estimated: false,
            height: stream.height,
            audio_only: stream.audio_only,
            source: FormatSource::Stream,
            url: Some(stream.url),
        })
        .collect();

    crate::ytdlp::MediaProbe {
        title: resolved.title,
        // A broadcast has no length until it ends.
        duration: None,
        live: true,
        formats,
    }
}

/// Describe everything the browser watched this page load, as picker rows.
///
/// Two kinds arrive together and are told apart by what they are, not by
/// where they came from: a playlist is recorded with ffmpeg, and a plain file
/// is fetched by the downloader, which is far quicker at it and can resume.
async fn stream_listing(
    request: &DownloadRequest,
    proxies: &crate::network::ProxyManager,
) -> Result<crate::ytdlp::MediaProbe> {
    use crate::ytdlp::FormatSource;

    let proxy_url = proxies
        .resolve_for("stream-probe", crate::network::Engine::Ffmpeg)
        .context("format discovery cannot use the configured proxy")?
        .map(|proxy| proxy.url());

    // Nothing was watched loading. The address itself is still worth opening:
    // plenty of pages yt-dlp has never heard of *are* the media -- a bare
    // `.mp4`, an `.m3u8` pasted into the bar, a camera's RTSP address -- and
    // ffprobe answers that question definitively by opening it. A page that
    // is only a page fails here in a second and costs nothing.
    //
    // Which of the two lists it belongs in is decided by what it is: a
    // playlist has to be recorded, and anything else is a file the downloader
    // fetches in sixteen pieces and can resume. Sending an `.mp4` to ffmpeg
    // instead would work and be several times slower.
    let fallback;
    let loaded = downloadable(&request.files);
    let (watched_streams, watched_files) = if request.streams.is_empty() && loaded.is_empty() {
        // The address itself, with any "just this slice" parameter taken
        // off it. Trimmed rather than dropped: an address the reader typed
        // is always worth trying, and there is nothing else to fall back to.
        fallback =
            vec![crate::stream::whole_file(&request.url).unwrap_or_else(|| request.url.clone())];
        if is_playlist(&fallback[0]) {
            (&fallback[..], &[][..])
        } else {
            (&[][..], &fallback[..])
        }
    } else {
        (&request.streams[..], &loaded[..])
    };

    let (streams, files) = futures::future::join(
        crate::stream::describe_all(
            watched_streams,
            |url| candidate_headers(request, url),
            proxy_url.as_deref(),
        ),
        crate::stream::describe_all(
            watched_files,
            |url| candidate_headers(request, url),
            proxy_url.as_deref(),
        ),
    )
    .await;

    // One row per quality, not per address: a master playlist is a list of
    // qualities, and offering only its best would throw the rest away.
    let mut rows: Vec<crate::ytdlp::MediaFormat> = Vec::new();
    let mut live = false;

    // A manifest the page was playing is recordable whether or not anything
    // could describe it.
    //
    // This is the hole that made Snatch useless for live streams. Every way
    // of describing a page can fail at once -- yt-dlp refuses a private
    // event, streamlink does not know the site, ffprobe cannot read the
    // manifest inside the few seconds it is given, which is ordinary for a
    // broadcast because it has to pull segments to answer. The manifest is
    // still right there, still being played, and ffmpeg given that address
    // and the player's own headers records it perfectly well. Dropping it
    // because nobody could describe it turned a recordable broadcast into
    // "no qualities found", which is the one answer that was never true.
    //
    // So description is what improves a row -- a quality list, a length --
    // and never what permits one. These are added first because a page that
    // is broadcasting is what the reader is there for.
    // The same list `describe_all` worked from, so an address it never
    // reached is not offered either -- a page can put two dozen manifests
    // past the browser, and only the first few are ever looked at.
    for url in &crate::stream::candidates(watched_streams) {
        if streams.iter().any(|(described, _)| described == url) {
            continue;
        }
        log::info!("nothing could describe {url}; offering it as a recording anyway");
        live = true;
        rows.push(crate::ytdlp::MediaFormat {
            id: String::new(),
            // No quality is claimed, because none was measured. Saying
            // "1080p" here on a guess would be worse than saying nothing.
            label: "Live stream".to_owned(),
            // What `stream::record` will actually write for it, so the row
            // and the file agree: TS for a playlist, Matroska for anything
            // whose codecs nothing has seen.
            ext: if crate::stream::is_hls(url) {
                "ts"
            } else {
                "mkv"
            }
            .to_owned(),
            size: None,
            estimated: false,
            height: None,
            audio_only: false,
            source: crate::ytdlp::FormatSource::Stream,
            url: Some(url.clone()),
        });
    }
    for (source, url, info) in streams
        .into_iter()
        .map(|(url, info)| (FormatSource::Stream, url, info))
        .chain(
            files
                .into_iter()
                .map(|(url, info)| (FormatSource::File, url, info)),
        )
    {
        // Only a playlist can be live. A file has already finished being
        // whatever it is, however little ffprobe could measure about it.
        live = live || (source == FormatSource::Stream && info.is_live());
        // A file is downloaded as it is, so it keeps its own extension; only a
        // recording gets to choose a container.
        let ext = match source {
            FormatSource::File => {
                crate::stream::extension_of(&url).unwrap_or_else(|| info.container().to_owned())
            }
            _ => info.container().to_owned(),
        };
        let qualities: Vec<Option<crate::stream::Rendition>> = match source {
            // Every quality of a playlist is separately recordable.
            FormatSource::Stream if !info.renditions.is_empty() => {
                info.renditions.iter().copied().map(Some).collect()
            }
            // A file is one thing however many streams ffprobe found in it.
            _ => vec![info.renditions.first().copied()],
        };
        for rendition in qualities {
            rows.push(crate::ytdlp::MediaFormat {
                id: String::new(),
                label: match (&rendition, source) {
                    // A file is never live, however little ffprobe could
                    // measure about it.
                    (Some(rendition), FormatSource::File) => info.file_label_for(rendition),
                    (Some(rendition), _) => info.label_for(rendition),
                    (None, _) => info.label(),
                },
                ext: ext.clone(),
                // Only a file has a size worth showing. ffprobe reports the
                // size of a *playlist* as the playlist's own few hundred
                // bytes, which would put "385 B" beside a two-hour stream.
                size: match source {
                    FormatSource::File => info.size,
                    _ => None,
                },
                estimated: false,
                height: rendition.and_then(|rendition| rendition.height),
                audio_only: !info.has_video(),
                source,
                url: Some(url.clone()),
            });
        }
    }

    // Best first, and only one row per description. A player fetches its
    // master playlist and then the rendition inside it, which come back as
    // two rows saying exactly the same thing.
    //
    // Kept per source, not per label: a plain file and a playlist of the same
    // programme describe themselves identically, and they are different
    // answers -- one is recorded and one is fetched in sixteen pieces.
    rows.sort_by_key(|row| std::cmp::Reverse(row.height));
    let mut seen: Vec<(String, crate::ytdlp::FormatSource)> = Vec::new();
    rows.retain(|row| {
        let key = (row.label.clone(), row.source);
        if seen.contains(&key) {
            return false;
        }
        seen.push(key);
        true
    });

    Ok(crate::ytdlp::MediaProbe {
        title: request.filename.clone(),
        duration: None,
        live,
        formats: rows,
    })
}

#[cfg(test)]
mod fallback_tests {
    use super::*;
    use crate::ytdlp::FormatSource;

    /// A proxy table with nothing in it, so every probe goes direct.
    fn test_proxies() -> crate::network::ProxyManager {
        let path = std::env::temp_dir().join(format!(
            "snatch-ipc-test-proxies-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        crate::network::ProxyManager::load(path)
    }

    #[test]
    fn a_playlist_is_recorded_and_a_file_is_downloaded() {
        // Only ffmpeg can follow a playlist, and only it speaks these
        // schemes; everything else is a file the downloader fetches in
        // sixteen pieces and can resume, which is several times quicker.
        assert!(is_playlist("https://c.example/master.m3u8"));
        assert!(is_playlist("https://c.example/stream.mpd?token=abc"));
        assert!(is_playlist("rtmp://live.example/app/key"));
        assert!(is_playlist("rtsp://camera.local/stream1"));
        assert!(is_playlist("srt://live.example:9000"));

        assert!(!is_playlist("https://c.example/video.mp4"));
        assert!(!is_playlist("https://c.example/video.mp4?sig=xyz"));
        // No extension at all is a file until something says otherwise: a
        // signed CDN URL ending in a token is the common shape, and ffprobe
        // is what settles it.
        assert!(!is_playlist("https://c.example/media/9f8a7b6c"));
    }

    /// The image failure that started this: gallery-dl's own words for it.
    #[test]
    fn a_cut_connection_says_what_to_do_about_it() {
        // What gallery-dl printed on a site that resolves, accepts a TCP
        // connection, and is then cut mid-handshake.
        let raw = "HttpError: ConnectionError: ('Connection aborted.', \
                   ConnectionResetError(104, 'Connection reset by peer'))";
        let shown = crate::network::explain_failure(raw);
        assert!(shown.starts_with(raw), "the original wording is kept");
        assert!(shown.contains("proxy"), "and it says what to try: {shown}");

        // aria2 and ffmpeg words for the same thing.
        assert!(crate::network::cut_off_hint("SSL/TLS handshake failure").is_some());
        assert!(
            crate::network::cut_off_hint("[SSL: SSLV3_ALERT_HANDSHAKE_FAILURE] alert").is_some()
        );

        // An ordinary refusal is left alone: this is a real answer from the
        // site, and telling the reader to try a proxy would be wrong.
        for ordinary in ["HTTP Error 404: Not Found", "HTTP Error 403: Forbidden"] {
            assert_eq!(crate::network::explain_failure(ordinary), ordinary);
        }
    }

    /// A broadcast the browser is playing must be recordable, full stop.
    ///
    /// This is the hole that made Snatch useless for live streams. Every way
    /// of *describing* a page can fail at once -- yt-dlp refuses a private
    /// event, streamlink does not know the site, ffprobe cannot read the
    /// manifest in the time it is given -- and the manifest is still right
    /// there, being played, with the headers that make it work. Dropping it
    /// because nothing could describe it turned a recordable broadcast into
    /// "no qualities found", which is the one answer that is never true.
    ///
    /// The address here refuses connections, so ffprobe cannot say anything
    /// about it at all. The row still has to exist.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_manifest_nothing_could_describe_is_still_offered_to_record() {
        let request = crate::types::DownloadRequest {
            streams: vec!["http://127.0.0.1:1/live/master.m3u8".to_owned()],
            ..crate::types::DownloadRequest::from_url(
                "https://private.example/event/12345".to_owned(),
            )
        };

        let probe = stream_listing(&request, &test_proxies()).await.unwrap();
        assert_eq!(
            probe.formats.len(),
            1,
            "the manifest the page was playing was dropped: {:?}",
            probe.formats
        );
        let row = &probe.formats[0];
        assert_eq!(row.source, FormatSource::Stream, "it has to be recorded");
        assert_eq!(
            row.url.as_deref(),
            Some("http://127.0.0.1:1/live/master.m3u8")
        );
        // TS, because it is a playlist -- and the same container the
        // recording will actually write, so the row does not promise one
        // file and deliver another.
        assert_eq!(row.ext, "ts");
        // Nothing measured it, so it must not claim a size.
        assert_eq!(row.size, None);
        assert!(
            probe.live,
            "an undescribable manifest is offered as a broadcast"
        );
    }

    /// A busy page must not turn into a wall of identical rows.
    ///
    /// Offering a manifest nothing could describe is right; offering every
    /// manifest a video-heavy page ever fetched is not. Two things stop that:
    /// only the handful ffprobe was given are considered at all, and rows
    /// that say the same thing collapse into one.
    ///
    /// The survivor is the freshest, because the browser sends them freshest
    /// first and the freshest is the one the player is using now. That
    /// matters: an undescribed row carries no quality to tell it apart, so
    /// which one is kept is the whole of the choice being made for the
    /// reader.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_page_full_of_manifests_offers_one_row_for_the_freshest() {
        // All refuse connections, so nothing can be described.
        let streams: Vec<String> = (0..24)
            .map(|n| format!("http://127.0.0.1:1/ad-{n}/master.m3u8"))
            .collect();
        assert!(
            crate::stream::candidates(&streams).len() <= 8,
            "a page should not get two dozen probes"
        );

        let request = crate::types::DownloadRequest {
            streams: streams.clone(),
            ..crate::types::DownloadRequest::from_url("https://feed.example/".to_owned())
        };
        let probe = stream_listing(&request, &test_proxies()).await.unwrap();
        assert_eq!(probe.formats.len(), 1, "{:?}", probe.formats);
        assert_eq!(
            probe.formats[0].url.as_deref(),
            Some(streams[0].as_str()),
            "the freshest manifest is the one the player is on"
        );
        assert!(probe.live);
    }

    /// The bug this guards: a forty-minute film offered as four seconds.
    ///
    /// Both shapes were reproduced against the running app. Handing it the
    /// audio address of a YouTube video listed one "Audio stream" row and no
    /// video at all; handing it the same video address with `range=` on the
    /// end listed a "360p" row that was 512 KB of a 17 MB file. Neither was
    /// reported as a failure -- they downloaded, and what landed was wrong.
    #[test]
    fn a_slice_of_a_file_becomes_the_whole_file() {
        let sliced =
            "https://r1.example/videoplayback?id=9f8a&mime=video%2Fmp4&range=0-524287&rn=3&rbuf=0";
        assert_eq!(
            downloadable(&[sliced.to_owned()]),
            vec!["https://r1.example/videoplayback?id=9f8a&mime=video%2Fmp4".to_owned()]
        );
    }

    #[test]
    fn the_signature_on_the_rest_of_the_query_survives() {
        // Re-encoding the query is how a CDN's signature stops matching, so
        // every parameter that is kept has to come out byte for byte.
        let signed = "https://r1.example/v?sig=a%2Fb%3Dc&range=10-20&expire=99";
        assert_eq!(
            crate::stream::whole_file(signed).as_deref(),
            Some("https://r1.example/v?sig=a%2Fb%3Dc&expire=99")
        );
        // Nothing to trim, so nothing is rewritten.
        assert_eq!(
            crate::stream::whole_file("https://r1.example/v?sig=a%2Fb"),
            None
        );
    }

    #[test]
    fn a_hundred_slices_of_one_file_are_one_row() {
        // A page that streams asks for the same file over and over. Before
        // this they arrived as a hundred separate offers of the same video.
        let slices: Vec<String> = (0..100)
            .map(|n| {
                format!(
                    "https://r1.example/v?id=1&range={}-{}",
                    n * 1000,
                    n * 1000 + 999
                )
            })
            .collect();
        assert_eq!(
            downloadable(&slices),
            vec!["https://r1.example/v?id=1".to_owned()]
        );
    }

    #[test]
    fn a_piece_of_a_stream_is_dropped_rather_than_offered() {
        // There is no whole file behind these to ask for instead. The
        // manifest is the answer, and it arrives on the same request.
        let pieces = vec![
            "https://c.example/chunk-00042.m4s".to_owned(),
            "https://c.example/seg.cmfv".to_owned(),
            "https://r1.example/videoplayback?id=9f8a&sq=137".to_owned(),
        ];
        assert!(downloadable(&pieces).is_empty());
    }

    #[test]
    fn an_ordinary_file_is_left_exactly_as_it_is() {
        // Including one whose query happens to contain the word `sq`, which
        // is a search box on plenty of sites and a sequence number on none of
        // them unless it is all digits.
        let files = vec![
            "https://c.example/film.mp4".to_owned(),
            "https://c.example/find?sq=holiday&page=2".to_owned(),
        ];
        assert_eq!(downloadable(&files), files);
    }

    /// The whole point of the fallback, end to end.
    ///
    /// yt-dlp reports no codecs at all for a bare media URL -- checked
    /// against 2026.08.19 -- so a page that is simply an `.mp4` produces an
    /// empty listing and, before this, an error message. Opening the address
    /// answers the question properly, and the reader gets a row to click.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_page_yt_dlp_cannot_read_is_still_offered() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir = std::env::temp_dir().join(format!("snatch-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch directory");
        let clip = dir.join("clip.mp4");
        let built = tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-nostdin",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x240:rate=10:duration=1",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-movflags",
                "+faststart",
                "-y",
            ])
            .arg(&clip)
            .output()
            .await;
        match built {
            Ok(output) if output.status.success() => {}
            _ => {
                eprintln!("skipping: ffmpeg is not available");
                std::fs::remove_dir_all(&dir).ok();
                return;
            }
        }

        let body = std::fs::read(&clip).expect("read the clip");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let body = body.clone();
                tokio::spawn(async move {
                    let mut scratch = [0u8; 4096];
                    let _ = socket.read(&mut scratch).await;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\n\
                         Content-Length: {}\r\nAccept-Ranges: bytes\r\n\
                         Connection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        // Nothing observed: no manifests, no files. Exactly what arrives from
        // a page whose video was already in the browser's cache.
        let request = DownloadRequest::from_url(format!("http://127.0.0.1:{port}/clip.mp4"));
        assert!(request.streams.is_empty() && request.files.is_empty());

        let probe = stream_listing(&request, &test_proxies()).await.unwrap();
        assert_eq!(probe.formats.len(), 1, "{:?}", probe.formats);
        let row = &probe.formats[0];
        // Fetched by the downloader, not recorded: it is a finished file.
        assert_eq!(row.source, FormatSource::File);
        assert_eq!(row.height, Some(240));
        assert_eq!(row.ext, "mp4");
        assert!(row.size.is_some(), "a file knows how big it is");
        assert!(!probe.live);

        std::fs::remove_dir_all(&dir).ok();
    }
}
