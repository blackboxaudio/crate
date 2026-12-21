//! Downloading an HLS audio stream into one playable file.
//!
//! SoundCloud serves tracks as a VOD media playlist of fragmented MP4: an init segment
//! (`EXT-X-MAP`) followed by plain media segments. Those concatenate byte for byte into a valid
//! fragmented MP4, so nothing is remuxed. AVFoundation, WebKit and Chromium all report the right
//! duration and seek correctly in the result (its header durations are already zero, which is
//! what `fmp4` has to arrange for YouTube's files).
//!
//! The parser rejects any playlist that plain concatenation would get wrong, so an unexpected
//! format fails the download instead of caching a broken file.

use std::io::Write;

use futures::StreamExt;
use reqwest::Url;

use crate::error::{CrateError, Result};

/// What a downloaded playlist is served as.
pub(crate) const CONTENT_TYPE: &str = "audio/mp4";

/// Segments fetched at once. Playback starts only once the whole file is on disk, and the proxy's
/// client opens a connection per request, so fetching ~10 s segments one by one is slow to start.
const PARALLEL_SEGMENTS: usize = 6;

const SEGMENT_ATTEMPTS: u32 = 2;

/// Largest segment held in memory. SoundCloud's are about 200 KB.
const MAX_SEGMENT_SIZE: usize = 4 * 1024 * 1024;

/// Largest playlist accepted. Signed URLs make SoundCloud's about 1 KB per segment, so this still
/// covers a mix of many hours.
const MAX_PLAYLIST_SIZE: usize = 8 * 1024 * 1024;

#[derive(Debug, PartialEq)]
struct MediaPlaylist {
    init: Url,
    segments: Vec<Url>,
}

pub(crate) struct HlsDownload {
    pub written: u64,
    /// `false` when the size cap cut the track short.
    pub complete: bool,
}

pub(crate) fn is_playlist_url(url: &str) -> bool {
    Url::parse(url).is_ok_and(|u| u.path().ends_with(".m3u8"))
}

/// Download every segment of a playlist into `out`, in order. Stops at a segment boundary once
/// `max_size` is reached, so a capped file still plays. Any segment failing fails the download:
/// a gap or an early end would otherwise be cached as if it were the whole track.
pub(crate) async fn download(
    client: &reqwest::Client,
    playlist_url: &str,
    out: &mut std::fs::File,
    max_size: u64,
) -> Result<HlsDownload> {
    let response = client
        .get(playlist_url)
        .send()
        .await
        .map_err(|e| CrateError::Discovery(format!("HLS playlist request failed: {e:#}")))?;
    let status = response.status();
    if !status.is_success() {
        return Err(CrateError::Discovery(format!(
            "HLS playlist returned {status}"
        )));
    }
    let base = response.url().clone();
    let body = read_capped(response, MAX_PLAYLIST_SIZE).await?;
    let playlist = parse_media_playlist(&String::from_utf8_lossy(&body), &base)?;
    let segment_count = playlist.segments.len();
    log::info!("HLS download started: {segment_count} segments");

    let parts = std::iter::once(playlist.init).chain(playlist.segments);
    let mut downloads = futures::stream::iter(parts)
        .map(|url| fetch_segment(client.clone(), url))
        .buffered(PARALLEL_SEGMENTS);

    let mut written: u64 = 0;
    while let Some(segment) = downloads.next().await {
        let segment = segment?;
        if written + segment.len() as u64 > max_size {
            log::info!("HLS stream exceeds the size cap, keeping the first {written} bytes");
            return Ok(HlsDownload {
                written,
                complete: false,
            });
        }
        out.write_all(&segment)?;
        written += segment.len() as u64;
    }

    Ok(HlsDownload {
        written,
        complete: true,
    })
}

async fn fetch_segment(client: reqwest::Client, url: Url) -> Result<Vec<u8>> {
    let mut last_error = CrateError::Discovery("HLS segment was not requested".into());
    for attempt in 0..SEGMENT_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        match try_fetch_segment(&client, url.clone()).await {
            Ok(segment) => return Ok(segment),
            Err(e) => last_error = e,
        }
    }
    Err(last_error)
}

async fn try_fetch_segment(client: &reqwest::Client, url: Url) -> Result<Vec<u8>> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| CrateError::Discovery(format!("HLS segment request failed: {e:#}")))?;
    let status = response.status();
    if !status.is_success() {
        return Err(CrateError::Discovery(format!(
            "HLS segment returned {status}"
        )));
    }
    read_capped(response, MAX_SEGMENT_SIZE).await
}

/// Read a response body, giving up as soon as it grows past `max_size`.
async fn read_capped(mut response: reqwest::Response, max_size: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| CrateError::Discovery(format!("HLS response body failed: {e:#}")))?
    {
        if body.len() + chunk.len() > max_size {
            return Err(CrateError::Discovery(format!(
                "HLS response is larger than {max_size} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Parse a complete, unencrypted fragmented-MP4 media playlist; anything else is an error.
fn parse_media_playlist(text: &str, base: &Url) -> Result<MediaPlaylist> {
    let unsupported =
        |what: &str| CrateError::Discovery(format!("Unsupported HLS playlist: {what}"));
    let resolve = |uri: &str| {
        base.join(uri)
            .map_err(|e| CrateError::Discovery(format!("Invalid HLS segment URL: {e}")))
    };

    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    if lines.next() != Some("#EXTM3U") {
        return Err(unsupported("missing #EXTM3U header"));
    }

    let mut init: Option<Url> = None;
    let mut segments = Vec::new();
    let mut ended = false;

    for line in lines {
        if !line.starts_with('#') {
            segments.push(resolve(line)?);
            continue;
        }
        let (tag, attributes) = line.split_once(':').unwrap_or((line, ""));
        match tag {
            "#EXT-X-ENDLIST" => ended = true,
            "#EXT-X-MAP" => {
                let (before, uri, after) =
                    split_uri(attributes).ok_or_else(|| unsupported("init segment has no URI"))?;
                if before.contains("BYTERANGE=") || after.contains("BYTERANGE=") {
                    return Err(unsupported("byte ranges"));
                }
                let url = resolve(uri)?;
                if init.as_ref().is_some_and(|existing| *existing != url) {
                    return Err(unsupported("more than one init segment"));
                }
                init = Some(url);
            }
            "#EXT-X-KEY" if !attributes.split(',').any(|a| a.trim() == "METHOD=NONE") => {
                return Err(unsupported("encrypted segments"));
            }
            "#EXT-X-STREAM-INF" => return Err(unsupported("master playlist")),
            "#EXT-X-BYTERANGE" => return Err(unsupported("byte ranges")),
            "#EXT-X-DISCONTINUITY" => return Err(unsupported("discontinuity")),
            _ => {}
        }
    }

    if !ended {
        return Err(unsupported("no #EXT-X-ENDLIST"));
    }
    if segments.is_empty() {
        return Err(unsupported("no segments"));
    }
    let init = init.ok_or_else(|| unsupported("no init segment"))?;
    Ok(MediaPlaylist { init, segments })
}

/// Split an attribute list around its quoted `URI` value: `(before, uri, after)`.
fn split_uri(attributes: &str) -> Option<(&str, &str, &str)> {
    let (before, rest) = attributes.split_once("URI=\"")?;
    let (uri, after) = rest.split_once('"')?;
    Some((before, uri, after))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::download_stream_to_disk;

    const BASE: &str = "https://cdn.example/track/aac_160k/playlist.m3u8?expires=1";

    /// The shape SoundCloud serves, with its query strings shortened.
    const PLAYLIST: &str = "#EXTM3U\n\
        #EXT-X-VERSION:7\n\
        #EXT-X-TARGETDURATION:10\n\
        #EXT-X-MEDIA-SEQUENCE:0\n\
        #EXT-X-PLAYLIST-TYPE:VOD\n\
        #EXT-X-MAP:URI=\"https://cdn.example/track/aac_160k/init.mp4?expires=1&Policy=a,b\"\n\
        #EXTINF:9.984580,\n\
        https://cdn.example/track/aac_160k/data000.m4s?expires=1&Policy=a\n\
        #EXTINF:4.5,\n\
        data001.m4s?expires=1\n\
        #EXT-X-ENDLIST\n";

    fn parse(text: &str) -> Result<MediaPlaylist> {
        parse_media_playlist(text, &Url::parse(BASE).unwrap())
    }

    fn parse_error(text: &str) -> String {
        parse(text).unwrap_err().to_string()
    }

    #[test]
    fn recognizes_playlist_urls_by_path() {
        assert!(is_playlist_url(BASE));
        assert!(!is_playlist_url(
            "https://cf-media.sndcdn.com/x.128.mp3?Policy=y.m3u8"
        ));
        assert!(!is_playlist_url("not a url"));
    }

    #[test]
    fn parses_init_and_segments_in_order() {
        let playlist = parse(PLAYLIST).unwrap();
        assert_eq!(
            playlist.init.as_str(),
            "https://cdn.example/track/aac_160k/init.mp4?expires=1&Policy=a,b"
        );
        let segments: Vec<&str> = playlist.segments.iter().map(Url::as_str).collect();
        assert_eq!(
            segments,
            [
                "https://cdn.example/track/aac_160k/data000.m4s?expires=1&Policy=a",
                "https://cdn.example/track/aac_160k/data001.m4s?expires=1",
            ]
        );
    }

    #[test]
    fn accepts_crlf_line_endings() {
        assert_eq!(
            parse(&PLAYLIST.replace('\n', "\r\n")).unwrap(),
            parse(PLAYLIST).unwrap()
        );
    }

    #[test]
    fn rejects_playlists_that_cannot_be_concatenated() {
        let with = |line: &str| PLAYLIST.replacen("#EXTINF", &format!("{line}\n#EXTINF"), 1);

        assert!(
            parse_error(&with("#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://x\""))
                .contains("encrypted")
        );
        assert!(parse(&with("#EXT-X-KEY:METHOD=NONE")).is_ok());
        assert!(parse_error(&with("#EXT-X-BYTERANGE:100@0")).contains("byte ranges"));
        assert!(parse_error(&with("#EXT-X-MAP:URI=\"other.mp4\"")).contains("more than one"));
        assert!(parse_error(&with("#EXT-X-DISCONTINUITY")).contains("discontinuity"));
        assert!(
            parse_error("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=160000\nlow.m3u8\n")
                .contains("master playlist")
        );
    }

    #[test]
    fn rejects_incomplete_playlists() {
        assert!(parse_error(&PLAYLIST.replace("#EXT-X-ENDLIST", "")).contains("ENDLIST"));
        assert!(parse_error(&PLAYLIST.replace("#EXT-X-MAP", "#EXT-X-OTHER")).contains("init"));
        assert!(parse_error("#EXTM3U\n#EXT-X-ENDLIST\n").contains("no segments"));
        assert!(parse_error("<html></html>").contains("#EXTM3U"));
    }

    /// Serve `playlist.m3u8` with `segments` segments of 10 bytes each, each filled with its own
    /// index. Earlier segments answer later, so ordering has to come from the downloader. The
    /// segment `broken` answers 404.
    async fn serve_hls(segments: u8, broken: Option<u8>) -> String {
        use axum::{extract::Path, http::StatusCode, response::IntoResponse, routing::get};

        let playlist = (0..segments).fold(
            String::from("#EXTM3U\n#EXT-X-MAP:URI=\"seg/255\"\n"),
            |acc, i| format!("{acc}#EXTINF:10,\nseg/{i}\n"),
        ) + "#EXT-X-ENDLIST\n";

        let app = axum::Router::new()
            .route("/playlist.m3u8", get(move || async move { playlist }))
            .route(
                "/seg/:index",
                get(move |Path(index): Path<u8>| async move {
                    if Some(index) == broken {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    let delay = u64::from(segments.saturating_sub(index)) * 10;
                    tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                    vec![index; 10].into_response()
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        format!("http://{addr}/playlist.m3u8")
    }

    fn temp_path() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("crate-hls-{}", uuid::Uuid::new_v4()))
    }

    #[tokio::test]
    async fn downloads_segments_in_order() {
        let url = serve_hls(9, None).await;
        let dest = temp_path();

        let (content_type, size) =
            download_stream_to_disk(&reqwest::Client::new(), &url, "", &dest)
                .await
                .unwrap();

        let expected: Vec<u8> = std::iter::once(255)
            .chain(0..9)
            .flat_map(|index| [index; 10])
            .collect();
        assert_eq!(std::fs::read(&dest).unwrap(), expected);
        assert_eq!(size, expected.len() as u64);
        assert_eq!(content_type, CONTENT_TYPE);
        std::fs::remove_file(dest).unwrap();
    }

    #[tokio::test]
    async fn failed_segment_leaves_no_file_behind() {
        let url = serve_hls(4, Some(2)).await;
        let dest = temp_path();

        let error = download_stream_to_disk(&reqwest::Client::new(), &url, "", &dest)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("404"), "{error}");
        assert!(!dest.exists());
        assert!(!dest.with_extension("part").exists());
    }

    #[tokio::test]
    async fn oversized_responses_are_rejected() {
        let url = serve_hls(1, None).await;
        let segment_url = url.replace("playlist.m3u8", "seg/0");

        let response = reqwest::get(&segment_url).await.unwrap();
        assert_eq!(read_capped(response, 10).await.unwrap(), vec![0; 10]);

        let response = reqwest::get(&segment_url).await.unwrap();
        assert!(read_capped(response, 9).await.is_err());
    }

    #[tokio::test]
    async fn size_cap_cuts_at_a_segment_boundary() {
        let url = serve_hls(5, None).await;
        let path = temp_path();
        let mut file = std::fs::File::create(&path).unwrap();

        let result = download(&reqwest::Client::new(), &url, &mut file, 35)
            .await
            .unwrap();

        assert!(!result.complete);
        assert_eq!(result.written, 30);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 30);
        std::fs::remove_file(path).unwrap();
    }
}
