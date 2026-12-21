//! Picking a playable format from a SoundCloud track's `media.transcodings`, and reading how long
//! the resulting signed URL lasts.

use std::cmp::Reverse;

use serde_json::Value;

use crate::proxy::MAX_TOTAL_SIZE;

/// Order of preference among playable transcodings; the smallest value wins.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    /// One plain file.
    Progressive,
    /// HLS that fits the download cap: the higher the bitrate the better.
    Hls(Reverse<u64>),
    /// HLS that the download cap would cut short: the lower the bitrate, the more of it is kept.
    OversizedHls(u64),
}

/// The URLs of a track's playable transcodings, best first.
///
/// `None` means the page doesn't list the track's formats, which says nothing about whether it can
/// be played (sets include bare id stubs past the first few tracks). An empty list means every
/// listed format is a snippet, DRM-protected, or a container the app can't play.
pub(super) fn playable_transcodings(track: &Value) -> Option<Vec<String>> {
    let transcodings = track.get("media")?.get("transcodings")?.as_array()?;

    let mut playable: Vec<(Rank, String)> = transcodings
        .iter()
        .filter_map(|t| Some((rank(t, track)?, t.get("url")?.as_str()?.to_string())))
        .collect();
    playable.sort();
    Some(playable.into_iter().map(|(_, url)| url).collect())
}

/// `None` when the app can't play the transcoding. Encrypted HLS is excluded by its protocol name
/// (`cbc-encrypted-hls`, `ctr-encrypted-hls`).
fn rank(transcoding: &Value, track: &Value) -> Option<Rank> {
    if transcoding.get("snipped").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let format = transcoding.get("format")?;
    let mime = format.get("mime_type")?.as_str()?;

    match format.get("protocol")?.as_str()? {
        "progressive" if mime.starts_with("audio/mpeg") => Some(Rank::Progressive),
        "hls" if mime.starts_with("audio/mp4") => {
            let kbps = transcoding
                .get("preset")
                .and_then(Value::as_str)
                .and_then(preset_kbps)
                .unwrap_or(0);
            let duration_ms = transcoding
                .get("duration")
                .or_else(|| track.get("duration"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            // kbit/s * ms = bits; the extra 5% covers container overhead.
            let estimated_size = kbps * duration_ms / 8 * 105 / 100;
            Some(if estimated_size <= MAX_TOTAL_SIZE {
                Rank::Hls(Reverse(kbps))
            } else {
                Rank::OversizedHls(kbps)
            })
        }
        _ => None,
    }
}

/// Bitrate from a preset name such as `aac_160k`.
fn preset_kbps(preset: &str) -> Option<u64> {
    preset.rsplit('_').next()?.strip_suffix('k')?.parse().ok()
}

/// When a signed stream URL stops working, less a 60 s safety margin.
///
/// The expiry comes from the CloudFront `Policy`, not from the `expires` parameter beside it: a
/// playlist URL is signed for the track's length plus two minutes, while `expires` is the
/// two-hour limit on its segments.
pub(super) fn parse_soundcloud_expiry(stream_url: &str) -> String {
    let expires_at = policy_expiry(stream_url).unwrap_or_else(|| {
        log::warn!("Failed to parse CloudFront Policy expiry, falling back to 2 minutes");
        chrono::Utc::now() + chrono::Duration::minutes(3)
    });
    (expires_at - chrono::Duration::seconds(60)).to_rfc3339()
}

fn policy_expiry(stream_url: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    use base64::Engine;

    let policy = stream_url
        .split_once('?')?
        .1
        .split('&')
        .find_map(|p| p.strip_prefix("Policy="))?;

    // CloudFront swaps the characters that aren't URL-safe: + → -, = → _, / → ~
    let standard_b64: String = policy
        .chars()
        .map(|c| match c {
            '-' => '+',
            '_' => '=',
            '~' => '/',
            other => other,
        })
        .collect();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(standard_b64)
        .ok()?;
    let policy: Value = serde_json::from_slice(&decoded).ok()?;
    let epoch = policy
        .pointer("/Statement/0/Condition/DateLessThan/AWS:EpochTime")?
        .as_i64()?;
    chrono::DateTime::from_timestamp(epoch, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const AAC: &str = "audio/mp4; codecs=\"mp4a.40.2\"";
    const THREE_MINUTES: u64 = 180_000;

    fn transcoding(preset: &str, protocol: &str, mime: &str, snipped: bool) -> Value {
        json!({
            "url": format!("https://api-v2.soundcloud.com/media/{preset}/{protocol}"),
            "preset": preset,
            "snipped": snipped,
            "format": { "protocol": protocol, "mime_type": mime },
        })
    }

    fn track(duration_ms: u64, transcodings: Vec<Value>) -> Value {
        json!({ "id": 1, "duration": duration_ms, "media": { "transcodings": transcodings } })
    }

    /// The presets of the chosen transcodings, best first.
    fn chosen(track: &Value) -> Vec<String> {
        playable_transcodings(track)
            .expect("formats are listed")
            .iter()
            .map(|url| url.split('/').nth(4).unwrap().to_string())
            .collect()
    }

    /// What most tracks offered in December 2026.
    fn aac_hls() -> Vec<Value> {
        vec![
            transcoding("aac_96k", "hls", AAC, false),
            transcoding("aac_160k", "hls", AAC, false),
            transcoding("abr_sq", "hls", "audio/mpegurl", false),
        ]
    }

    #[test]
    fn picks_the_best_aac_hls() {
        assert_eq!(
            chosen(&track(THREE_MINUTES, aac_hls())),
            ["aac_160k", "aac_96k"]
        );
    }

    #[test]
    fn prefers_progressive_mp3() {
        let mut formats = aac_hls();
        formats.push(transcoding("mp3_1_0", "progressive", "audio/mpeg", false));
        assert_eq!(
            chosen(&track(THREE_MINUTES, formats)),
            ["mp3_1_0", "aac_160k", "aac_96k"]
        );
    }

    #[test]
    fn long_tracks_use_the_bitrate_that_fits_the_size_cap() {
        let minutes = |m: u64| m * 60_000;
        assert_eq!(chosen(&track(minutes(40), aac_hls()))[0], "aac_160k");
        assert_eq!(chosen(&track(minutes(60), aac_hls()))[0], "aac_96k");
        // Nothing fits: the lowest bitrate keeps the most audio.
        assert_eq!(chosen(&track(minutes(180), aac_hls()))[0], "aac_96k");
    }

    #[test]
    fn encrypted_and_snipped_formats_are_not_playable() {
        let formats = vec![
            transcoding("aac_160k", "cbc-encrypted-hls", AAC, false),
            transcoding("aac_160k", "ctr-encrypted-hls", AAC, false),
            transcoding("mp3_1_0", "progressive", "audio/mpeg", true),
            transcoding("aac_96k", "hls", AAC, true),
        ];
        assert_eq!(
            playable_transcodings(&track(THREE_MINUTES, formats)),
            Some(vec![])
        );
    }

    #[test]
    fn unlisted_formats_are_unknown_rather_than_unplayable() {
        assert_eq!(playable_transcodings(&json!({ "id": 1 })), None);
    }

    fn signed_url(policy: &str) -> String {
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD
            .encode(policy)
            .replace('+', "-")
            .replace('=', "_")
            .replace('/', "~");
        format!("https://cdn.example/playlist.m3u8?expires=1797710274&Policy={encoded}&Signature=x")
    }

    #[test]
    fn expiry_comes_from_the_policy() {
        // One to three trailing spaces cover every padding length; `>>>???` encodes to + and /.
        for padding in [" ", "  ", "   "] {
            let policy = format!(
                r#"{{"Statement":[{{"Resource":">>>???","Condition":{{"DateLessThan":{{"AWS:EpochTime":1797703194}}}}}}]}}{padding}"#
            );
            assert_eq!(
                parse_soundcloud_expiry(&signed_url(&policy)),
                chrono::DateTime::from_timestamp(1_797_703_134, 0)
                    .unwrap()
                    .to_rfc3339()
            );
        }
    }

    #[test]
    fn unreadable_policy_gets_a_short_expiry() {
        let expires_at = parse_soundcloud_expiry("https://cdn.example/playlist.m3u8?expires=1");
        let remaining = chrono::DateTime::parse_from_rfc3339(&expires_at)
            .unwrap()
            .signed_duration_since(chrono::Utc::now());
        assert!((100..=120).contains(&remaining.num_seconds()));
    }
}
