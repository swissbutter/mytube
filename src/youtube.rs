use icu_normalizer::ComposingNormalizerBorrowed;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    process::Command,
    time::SystemTime,
};
use url::Url;

#[derive(Clone, Deserialize, Serialize)]
pub struct Video {
    pub id: String,
    #[serde(deserialize_with = "normalized_title")]
    pub title: String,
    pub duration: Option<u64>,
    #[serde(default)]
    pub live: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<u64>,
}

#[derive(Deserialize)]
pub struct Catalog {
    #[serde(deserialize_with = "normalized_title")]
    pub title: String,
    #[serde(default, rename = "thumbnails", deserialize_with = "channel_avatar")]
    pub avatar: Option<String>,
    #[serde(skip)]
    pub live_checked: bool,
    #[serde(deserialize_with = "videos")]
    #[serde(rename = "entries")]
    pub videos: Vec<Video>,
}

pub fn normalized_title<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    let title = String::deserialize(deserializer)?;
    Ok(
        match ComposingNormalizerBorrowed::new_nfc().normalize(&title) {
            std::borrow::Cow::Borrowed(_) => title,
            std::borrow::Cow::Owned(normalized) => normalized,
        },
    )
}

fn channel_avatar<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let thumbnails =
        Option::<Vec<serde_json::Value>>::deserialize(deserializer)?.unwrap_or_default();
    let square = thumbnails.iter().find(|image| {
        let width = image["width"].as_u64();
        width.is_some_and(|width| width > 0) && width == image["height"].as_u64()
    });
    let avatar = square.or_else(|| {
        thumbnails
            .iter()
            .find(|image| image["id"] == "avatar_uncropped")
    });
    Ok(avatar
        .and_then(|image| image["url"].as_str())
        .map(str::to_owned))
}

fn videos<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<Video>, D::Error> {
    let entries = Vec::<serde_json::Value>::deserialize(deserializer)?;
    Ok(entries
        .into_iter()
        .filter(|entry| !matches!(entry["live_status"].as_str(), Some("is_upcoming")))
        .filter_map(|entry| video_from_metadata(&entry))
        .collect())
}

fn video_from_metadata(entry: &serde_json::Value) -> Option<Video> {
    let id = entry["id"].as_str()?;
    if id.len() != 11
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return None;
    }
    Some(Video {
        id: id.to_owned(),
        title: ComposingNormalizerBorrowed::new_nfc()
            .normalize(entry["title"].as_str()?)
            .into_owned(),
        duration: entry["duration"].as_f64().map(|duration| duration as u64),
        live: entry["live_status"] == "is_live" || entry["is_live"] == true,
        published_at: entry["release_timestamp"]
            .as_u64()
            .or_else(|| entry["timestamp"].as_u64()),
    })
}

pub fn channel_url(input: &str) -> Result<String, String> {
    let input = input.trim();
    let url = if input.starts_with('@') {
        format!("https://www.youtube.com/{input}")
    } else if !input.contains("://") {
        format!("https://{input}")
    } else {
        input.to_owned()
    };
    let invalid = || "YouTube 채널 주소 또는 @핸들을 입력하세요.".to_owned();
    let url = Url::parse(&url).map_err(|_| invalid())?;
    if !matches!(
        url.host_str(),
        Some("youtube.com" | "www.youtube.com" | "m.youtube.com")
    ) || !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return Err(invalid());
    }
    let segments: Vec<_> = url.path().trim_matches('/').split('/').collect();
    let channel = match segments.as_slice() {
        [handle]
        | [
            handle,
            "videos" | "shorts" | "streams" | "live" | "featured" | "playlists" | "community"
            | "about",
        ] if handle.starts_with('@') && handle.len() > 1 => format!("/{handle}"),
        [kind @ ("channel" | "c" | "user"), name]
        | [
            kind @ ("channel" | "c" | "user"),
            name,
            "videos" | "shorts" | "streams" | "live" | "featured" | "playlists" | "community"
            | "about",
        ] if !name.is_empty() => format!("/{kind}/{name}"),
        _ => return Err(invalid()),
    };
    Ok(format!("https://www.youtube.com{channel}/videos"))
}

fn yt_dlp() -> Command {
    let mut command = Command::new("yt-dlp");
    command.args([
        "--ignore-config",
        "--no-cache-dir",
        "--socket-timeout",
        "12",
        "--retries",
        "1",
        "--extractor-retries",
        "1",
    ]);
    command
}

fn failure(output: &str) -> &str {
    output
        .lines()
        .rev()
        .find(|line| line.contains("ERROR:"))
        .or_else(|| output.lines().rev().find(|line| !line.trim().is_empty()))
        .unwrap_or("원인을 확인할 수 없습니다.")
}

fn metadata(url: &str, limit: Option<&str>, language: &str) -> Result<Vec<u8>, String> {
    let mut command = yt_dlp();
    command.args(["--extractor-args", &format!("youtube:lang={language}")]);
    if language == "en" {
        // yt-dlp can parse the relative upload dates from English channel pages.
        command.args(["--extractor-args", "youtubetab:approximate_date"]);
    }
    command.args(["--flat-playlist", "--dump-single-json"]);
    if let Some(limit) = limit {
        command.args(["--playlist-end", limit]);
    }
    let output = command
        .args(["--", url])
        .output()
        .map_err(|error| format!("yt-dlp를 실행할 수 없습니다. {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "영상 목록을 가져오지 못했습니다. {}",
            failure(&String::from_utf8_lossy(&output.stderr))
        ));
    }
    Ok(output.stdout)
}

fn tab(url: &str, limit: &str, language: &str) -> Result<Catalog, String> {
    serde_json::from_slice(&metadata(url, Some(limit), language)?)
        .map_err(|error| format!("영상 목록을 읽지 못했습니다. {error}"))
}

fn direct_live(url: &str) -> (Option<Video>, bool) {
    match metadata(url, Some("1"), "ko") {
        Ok(bytes) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(entry) if !entry.is_null() => {
                (video_from_metadata(&entry).filter(|video| video.live), true)
            }
            _ => (None, false),
        },
        Err(error) => {
            let offline = error.contains("not currently live")
                || error.contains("is not live")
                || error.contains("no live videos")
                || error.contains("No live video")
                || error.contains("This live event will begin");
            (None, offline)
        }
    }
}

pub struct Broadcasts {
    pub title: Option<String>,
    pub avatar: Option<String>,
    pub videos: Vec<Video>,
    pub checked: bool,
}

pub fn broadcasts(url: &str) -> Broadcasts {
    let channel = url.trim_end_matches("/videos");
    let streams = tab(&format!("{channel}/streams"), "48", "ko").ok();
    let title = streams
        .as_ref()
        .map(|tab| tab.title.trim_end_matches(" - Live").to_owned());
    let avatar = streams.as_ref().and_then(|tab| tab.avatar.clone());
    let tab_found = streams.is_some();
    let mut videos: Vec<_> = streams
        .into_iter()
        .flat_map(|tab| tab.videos)
        .filter(|video| video.live)
        .collect();
    let checked = if videos.is_empty() {
        let (direct, checked) = direct_live(&format!("{channel}/live"));
        videos.extend(direct);
        tab_found || checked
    } else {
        true
    };
    Broadcasts {
        title,
        avatar,
        videos,
        checked,
    }
}

pub fn past_broadcasts(url: &str) -> Result<Vec<Video>, String> {
    // Allow room for ongoing and scheduled streams before filtering the replays.
    let limit = Some("48");
    let channel = url.trim_end_matches("/videos");
    let streams_url = format!("{channel}/streams");
    match metadata(&streams_url, limit, "ko") {
        Ok(bytes) => {
            let localized = parse_past_broadcasts(&bytes)?;
            if !localized.is_empty() {
                return Ok(localized);
            }
            // The English tab can identify archived streams through its relative date labels.
            let Ok(english) = metadata(&streams_url, limit, "en") else {
                return Ok(localized);
            };
            parse_past_broadcasts(&english)
        }
        Err(error) if error.contains("does not have a streams tab") => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

fn parse_past_broadcasts(bytes: &[u8]) -> Result<Vec<Video>, String> {
    #[derive(Deserialize)]
    struct Streams {
        entries: Vec<serde_json::Value>,
    }
    let streams: Streams = serde_json::from_slice(bytes)
        .map_err(|error| format!("라이브 목록을 읽지 못했습니다. {error}"))?;
    let mut seen = HashSet::new();
    Ok(streams
        .entries
        .iter()
        .filter(|entry| {
            entry["live_status"] == "was_live"
                || (entry["live_status"].is_null()
                    && entry["is_upcoming"] != true
                    && entry["duration"]
                        .as_f64()
                        .is_some_and(|duration| duration > 0.0))
        })
        .filter_map(video_from_metadata)
        .filter(|video| !video.live && seen.insert(video.id.clone()))
        .take(10)
        .collect())
}

pub fn avatar(url: &str) -> Option<String> {
    tab(url, "1", "ko").ok().and_then(|catalog| catalog.avatar)
}

pub fn merge_broadcasts(uploads: &mut Vec<Video>, mut live: Vec<Video>) {
    let mut seen = HashSet::new();
    live.append(uploads);
    live.retain(|video| seen.insert(video.id.clone()));
    *uploads = live;
}

const SECONDS_PER_DAY: u64 = 24 * 60 * 60;

pub fn korea_day(now: u64) -> (u64, u64) {
    let elapsed = (now + 9 * 60 * 60) % SECONDS_PER_DAY;
    (now.saturating_sub(elapsed), SECONDS_PER_DAY - elapsed)
}

fn refine_recent_dates(videos: &mut [Video]) {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let (midnight, _) = korea_day(now);
    // Relative timestamps are rounded to hours for recent uploads, or days for older ones.
    let mut candidates: Vec<_> = videos
        .iter_mut()
        .filter(|video| {
            !video.live
                && video.published_at.is_some_and(|timestamp| {
                    timestamp >= midnight.saturating_sub(60 * 60)
                        && timestamp < (midnight + 60 * 60).min(now + 1)
                })
        })
        .collect();
    if candidates.is_empty() {
        return;
    }
    let Ok(output) = yt_dlp()
        .args(["--skip-download", "--dump-json", "--ignore-errors", "--"])
        .args(
            candidates
                .iter()
                .map(|video| format!("https://www.youtube.com/watch?v={}", video.id)),
        )
        .output()
    else {
        return;
    };
    for line in output.stdout.split(|byte| *byte == b'\n') {
        let Ok(entry) = serde_json::from_slice::<serde_json::Value>(line) else {
            continue;
        };
        if let Some(video) = video_from_metadata(&entry)
            && let Some(timestamp) = video.published_at
            && let Some(candidate) = candidates
                .iter_mut()
                .find(|candidate| candidate.id == video.id)
        {
            candidate.published_at = Some(timestamp);
        }
    }
}

pub fn catalog(url: &str) -> Result<Catalog, String> {
    let (uploads, mut live) = std::thread::scope(|scope| {
        let streams = scope.spawn(|| broadcasts(url));
        let dates = scope.spawn(|| tab(url, "40", "en"));
        let localized = tab(url, "40", "ko");
        let dates = dates.join().unwrap();
        let uploads = localized.map(|mut catalog| {
            if let Ok(dates) = dates {
                let timestamps: HashMap<_, _> = dates
                    .videos
                    .into_iter()
                    .filter_map(|video| Some((video.id, video.published_at?)))
                    .collect();
                for video in &mut catalog.videos {
                    video.published_at = video
                        .published_at
                        .or_else(|| timestamps.get(&video.id).copied());
                }
            }
            refine_recent_dates(&mut catalog.videos);
            catalog
        });
        (uploads, streams.join().unwrap())
    });
    let mut catalog = match (uploads, live.title) {
        (Ok(catalog), _) => catalog,
        (Err(error), Some(title)) if error.contains("does not have a videos tab") => Catalog {
            title,
            avatar: live.avatar.clone(),
            live_checked: live.checked,
            videos: Vec::new(),
        },
        (Err(error), _) => return Err(error),
    };
    catalog.avatar = catalog.avatar.or(live.avatar);
    catalog.live_checked = live.checked;
    live.videos
        .extend(catalog.videos.extract_if(.., |video| video.live));
    merge_broadcasts(&mut catalog.videos, live.videos);
    Ok(catalog)
}

#[cfg(test)]
mod tests {
    use super::{korea_day, parse_past_broadcasts};

    #[test]
    fn korea_day_changes_at_1500_utc() {
        let midnight = 24 * 60 * 60 + 15 * 60 * 60;
        assert_eq!(korea_day(midnight - 1), (midnight - 24 * 60 * 60, 1));
        assert_eq!(korea_day(midnight), (midnight, 24 * 60 * 60));
    }

    #[test]
    fn archive_contains_only_completed_broadcasts_in_channel_order() {
        let videos = parse_past_broadcasts(
            br#"{"entries":[
                {"id":"aaaaaaaaaaa","title":"Current","live_status":"is_live"},
                {"id":"bbbbbbbbbbb","title":"Scheduled","live_status":"is_upcoming"},
                {"id":"ccccccccccc","title":"Upload","live_status":null},
                {"id":"ddddddddddd","title":"Processing","live_status":"post_live"},
                {"id":"eeeeeeeeeee","title":"Newest replay","live_status":"was_live","duration":600},
                {"id":"eeeeeeeeeee","title":"Duplicate","live_status":"was_live"},
                {"id":"fffffffffff","title":"Older replay","live_status":"was_live"},
                {"id":"ggggggggggg","title":"Replay without a status","duration":900},
                {"id":"hhhhhhhhhhh","title":"Upcoming without a status","duration":900,"is_upcoming":true}
            ]}"#,
        )
        .unwrap();

        assert_eq!(
            videos
                .iter()
                .map(|video| video.title.as_str())
                .collect::<Vec<_>>(),
            ["Newest replay", "Older replay", "Replay without a status"]
        );
        assert_eq!(videos[0].duration, Some(600));
        assert!(videos.iter().all(|video| !video.live));
    }
}
