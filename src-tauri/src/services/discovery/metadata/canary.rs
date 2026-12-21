//! Live canaries for the third-party discovery sources whose protocols change under us.
//!
//! These hit the real Bandcamp, SoundCloud, YouTube and Discogs endpoints, so they are `#[ignore]`d and run on
//! demand or from the scheduled `ci.canary.yml` workflow:
//!
//! ```sh
//! cd src-tauri && cargo test --features desktop -- --ignored canary_
//! ```
//!
//! The workflow runs one job per source, selected by the `canary_<source>` name prefix.
//!
//! A failure whose message starts with `INCONCLUSIVE` is YouTube's bot check rejecting the
//! caller's IP (common for datacenter ranges) rather than a protocol change; the workflow
//! reports those as warnings instead of opening an issue.
//!
//! The Discogs canary needs a credential at build time (see `discogs_auth.rs`); without one it
//! fails with `MISSING_CREDENTIAL`, which the workflow reports as a setup problem.

use super::discogs::fetch_discogs;
use super::youtube::{
    build_yt_client_with_config, extract_playlist_videos, fetch_yt_player_response_with_config,
    parse_playlist_header, parse_yt_initial_data, yt_session, YT_CLIENTS,
};
use super::{build_client, discogs_auth, fetch_metadata, YT_CONSENT_COOKIE};
use crate::error::{CrateError, Result};
use crate::proxy::download_stream_to_disk;
use crate::services::discovery::streams::{
    cdn_check_offset, extract_bandcamp_streams, extract_single_youtube_stream,
    extract_soundcloud_streams, select_audio_stream, StreamInfo,
};

/// Stable, non-age-gated, non-kids uploads; the last two are what Discogs release 249504 links.
const CANARY_VIDEO_IDS: &[&str] = &["dQw4w9WgXcQ", "7FwDP17XPlk", "hTWKbfoikeg"];
/// A 13-video artist playlist (Rick Astley - 50 (Album)).
const CANARY_PLAYLIST_ID: &str = "PLlaN88a7y2_oBUxLd3j23dkAFNtM-P24e";
/// Rick Astley - Never Gonna Give You Up, which carries a long `videos[]` list.
const CANARY_DISCOGS_RELEASE: &str = "https://www.discogs.com/release/249504";

/// More than one release per source, so a single takedown doesn't read as a protocol change.
const CANARY_BANDCAMP_RELEASES: &[&str] = &[
    "https://c418.bandcamp.com/album/minecraft-volume-alpha",
    "https://burial.bandcamp.com/album/untrue",
];
const CANARY_SOUNDCLOUD_RELEASES: &[&str] = &[
    "https://soundcloud.com/forss/flickermood",
    "https://soundcloud.com/forss/sets/soulhack",
];

/// Import a release the way the app does, so metadata breakage fails the canary too.
async fn check_metadata(url: &str) -> Result<()> {
    let fetched = fetch_metadata(url).await?;
    if fetched.artist.is_none() || fetched.title.is_none() || fetched.tracks.is_empty() {
        return Err(CrateError::Discovery(format!(
            "metadata incomplete: artist={:?} title={:?} tracks={}",
            fetched.artist,
            fetched.title,
            fetched.tracks.len()
        )));
    }
    Ok(())
}

/// Download a release's first stream in full with the proxy's own downloader. The file is kept in
/// `$CRATE_CANARY_OUT` when it is set.
async fn check_first_stream(source: &str, streams: &[StreamInfo]) -> Result<()> {
    let stream = streams
        .first()
        .ok_or_else(|| CrateError::Discovery("no streams".into()))?;
    let client = build_client()?;
    let keep_dir = std::env::var_os("CRATE_CANARY_OUT").map(std::path::PathBuf::from);
    let dest = keep_dir
        .clone()
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("crate-canary-{source}-{}", std::process::id()));
    let ua = stream.proxy_ua.as_deref().unwrap_or_default();
    let result = download_stream_to_disk(&client, &stream.stream_url, ua, &dest).await;
    if keep_dir.is_none() {
        let _ = std::fs::remove_file(&dest);
    }

    let (content_type, size) = result?;
    if !content_type.starts_with("audio/") || size < 100_000 {
        return Err(CrateError::Discovery(format!(
            "downloaded {size} bytes of {content_type:?}"
        )));
    }
    Ok(())
}

fn assert_some_release_works(source: &str, results: &[(&str, Result<()>)]) {
    for (url, result) in results {
        println!("{url}: {result:?}");
    }
    assert!(
        results.iter().any(|(_, result)| result.is_ok()),
        "{source} previews broke (protocol change?): {results:#?}"
    );
}

#[tokio::test]
#[ignore]
async fn canary_bandcamp_import_and_stream() {
    let mut results = Vec::new();
    for url in CANARY_BANDCAMP_RELEASES {
        let result = async {
            check_metadata(url).await?;
            let streams = extract_bandcamp_streams(url).await?;
            check_first_stream("bandcamp", &streams).await
        }
        .await;
        results.push((*url, result));
    }
    assert_some_release_works("Bandcamp", &results);
}

#[tokio::test]
#[ignore]
async fn canary_soundcloud_import_and_stream() {
    let mut results = Vec::new();
    for url in CANARY_SOUNDCLOUD_RELEASES {
        let result = async {
            check_metadata(url).await?;
            let (streams, _) = extract_soundcloud_streams(url, None).await?;
            check_first_stream("soundcloud", &streams).await
        }
        .await;
        results.push((*url, result));
    }
    assert_some_release_works("SoundCloud", &results);
}

fn is_bot_check(err: &str) -> bool {
    err.contains("LOGIN_REQUIRED") || err.contains("not a bot")
}

#[tokio::test]
#[ignore]
async fn canary_youtube_stream_extraction() {
    let mut failures = Vec::new();
    let mut bot_checks = Vec::new();

    for (idx, video_id) in CANARY_VIDEO_IDS.iter().enumerate() {
        if idx > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        }
        match extract_single_youtube_stream(video_id, 1).await {
            Ok(stream) => {
                let client = build_client().expect("client");
                let offset = cdn_check_offset(&stream.stream_url);
                let mut req = client
                    .get(&stream.stream_url)
                    .header("Range", format!("bytes={offset}-{offset}"));
                if let Some(ua) = &stream.proxy_ua {
                    req = req.header("User-Agent", ua);
                }
                match req.send().await {
                    Ok(resp) if resp.status().as_u16() == 206 => {
                        let ct = resp
                            .headers()
                            .get("Content-Type")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default()
                            .to_string();
                        if !ct.starts_with("audio/") {
                            failures.push(format!("{video_id}: CDN served content-type {ct:?}"));
                        }
                    }
                    Ok(resp) => failures.push(format!(
                        "{video_id}: CDN range request answered {}",
                        resp.status()
                    )),
                    Err(e) => failures.push(format!("{video_id}: CDN request failed: {e}")),
                }
            }
            Err(e) => {
                let msg = e.to_string();
                if is_bot_check(&msg) {
                    bot_checks.push(format!("{video_id}: {msg}"));
                } else {
                    failures.push(format!("{video_id}: {msg}"));
                }
            }
        }
    }

    assert!(
        failures.is_empty(),
        "YouTube stream extraction broke (protocol change?):\n{}",
        failures.join("\n")
    );
    assert!(
        bot_checks.len() < CANARY_VIDEO_IDS.len(),
        "INCONCLUSIVE: every video hit YouTube's bot check from this IP:\n{}",
        bot_checks.join("\n")
    );
}

/// Downloads a whole track through every client in the chain, using the proxy's own downloader.
/// The fallback is otherwise only exercised once the primary breaks, which is how a dead one
/// went unnoticed. Files are kept in `$CRATE_CANARY_OUT` when it is set.
#[tokio::test]
#[ignore]
async fn canary_youtube_full_download_per_client() {
    let keep_dir = std::env::var_os("CRATE_CANARY_OUT").map(std::path::PathBuf::from);
    let out_dir = keep_dir.clone().unwrap_or_else(std::env::temp_dir);
    let video_id = std::env::var("CRATE_CANARY_VIDEO").unwrap_or(CANARY_VIDEO_IDS[0].to_string());
    let download_client = build_client().expect("client");
    let mut failures = Vec::new();

    for config in YT_CLIENTS {
        let name = config.client_name;
        let session = yt_session().await;
        let client =
            build_yt_client_with_config(config, Some(session.jar.clone())).expect("client");
        let player =
            fetch_yt_player_response_with_config(&client, &video_id, config, &session.visitor_data)
                .await
                .expect("player response");

        let status = player["playabilityStatus"]["status"].as_str();
        if status == Some("LOGIN_REQUIRED") {
            println!("{name}: INCONCLUSIVE, bot check from this IP");
            continue;
        }
        let stream = match select_audio_stream(&player, config, &video_id, 1) {
            Ok(stream) => stream,
            Err(e) => {
                failures.push(format!("{name}: {status:?}: {e}"));
                continue;
            }
        };

        let expected = super::extract_query_param(&stream.stream_url, "clen")
            .and_then(|len| len.parse::<u64>().ok());
        let dest = out_dir.join(format!("crate-canary-{video_id}-{name}.m4a"));
        let ua = stream.proxy_ua.as_deref().unwrap_or_default();
        match download_stream_to_disk(&download_client, &stream.stream_url, ua, &dest).await {
            Ok((content_type, size)) => {
                println!("{name}: {size} bytes of {expected:?} ({content_type})");
                if expected.is_some_and(|len| len != size) {
                    failures.push(format!("{name}: got {size} bytes of {expected:?}"));
                }
            }
            Err(e) => failures.push(format!("{name}: {e}")),
        }
        if keep_dir.is_none() {
            let _ = std::fs::remove_file(&dest);
        }
    }

    assert!(
        failures.is_empty(),
        "YouTube client chain has a broken client:\n{}",
        failures.join("\n")
    );
}

#[tokio::test]
#[ignore]
async fn canary_youtube_playlist_page() {
    let client = build_client().expect("client");
    let html = client
        .get(format!(
            "https://www.youtube.com/playlist?list={CANARY_PLAYLIST_ID}"
        ))
        .header("Cookie", YT_CONSENT_COOKIE)
        .send()
        .await
        .expect("playlist page request")
        .text()
        .await
        .expect("playlist page body");

    let yt_data = parse_yt_initial_data(&html).expect("ytInitialData missing from playlist page");
    let (title, owner) = parse_playlist_header(&yt_data);
    assert!(
        title.as_deref().is_some_and(|t| !t.is_empty()),
        "playlist header title not found (header shape changed?)"
    );
    assert_eq!(
        owner.as_deref(),
        Some("Rick Astley"),
        "playlist owner not found"
    );

    // The page server-renders the playlist's available videos (6 of this album's 13 entries
    // are region-hidden), so the bar is "several parsed", not the full count.
    let videos = extract_playlist_videos(&yt_data);
    assert!(
        videos.len() >= 5,
        "expected >= 5 playlist videos, parsed {} (item renderer changed?)",
        videos.len()
    );
    assert!(
        videos
            .iter()
            .all(|v| v.title != "Untitled" && v.duration_ms.is_some()),
        "some playlist videos lost their title or duration: {videos:?}"
    );
}

#[tokio::test]
#[ignore]
async fn canary_discogs_release_videos() {
    if let Err(e) = discogs_auth::authorization() {
        panic!("{e}");
    }
    let client = build_client().expect("client");
    let fetched = fetch_discogs(&client, CANARY_DISCOGS_RELEASE)
        .await
        .expect("Discogs release fetch");
    assert_eq!(fetched.artist.as_deref(), Some("Rick Astley"));
    assert!(
        !fetched.tracks.is_empty(),
        "no tracks parsed from Discogs release"
    );
    assert!(
        fetched.tracks.iter().any(|t| t.video_id.is_some()),
        "no track received a YouTube video id from Discogs videos[]"
    );
}
