//! Direct TikTok audio extraction and playback via `yt-dlp`.
//!
//! Pasting a TikTok video link extracts the clip's actual audio stream (preserving
//! TikTok-exclusive remixes/edits) and stores its canonical URL in `tiktok-urls.json`
//! so saved tracks inside local playlists remain playable across restarts.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

use crate::model::{Link, Thumb, Track};
use crate::quality::{Codec, Origin, StreamInfo};
use crate::stream::Shared;
use crate::ytdlp;

const TRACK_PREFIX: &str = "tiktok_";
const URLS_FILE: &str = "tiktok-urls.json";
const CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BYTES: usize = 64 * 1024 * 1024;
const PAGE_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";

#[derive(Clone, Debug)]
struct CachedStream {
    url: String,
    headers: Vec<(String, String)>,
    duration_ms: u64,
    kbps: Option<u32>,
    codec: Codec,
    fetched_at: Instant,
}

const CACHE_MAX_ENTRIES: usize = 64;

static STREAM_CACHE: LazyLock<Mutex<HashMap<String, CachedStream>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn cache_stream(vid: String, stream: CachedStream) {
    let mut cache = STREAM_CACHE.lock().unwrap();
    cache.retain(|_, v| v.fetched_at.elapsed() < CACHE_TTL);
    if cache.len() >= CACHE_MAX_ENTRIES
        && let Some(oldest) = cache.iter().min_by_key(|(_, v)| v.fetched_at).map(|(k, _)| k.clone())
    {
        cache.remove(&oldest);
    }
    cache.insert(vid, stream);
}

// ------------------------------------------------------------------ ID helpers

pub fn is_track(id: &str) -> bool {
    video_id(id).is_some()
}

pub fn video_id(id: &str) -> Option<&str> {
    let rest = id.strip_prefix(TRACK_PREFIX)?;
    (!rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')).then_some(rest)
}

pub fn make_track_id(id: &str) -> String {
    format!("{TRACK_PREFIX}{id}")
}

// ------------------------------------------------------------------ URL index

pub fn load_urls(dir: &Path) -> HashMap<String, String> {
    std::fs::read(dir.join(URLS_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn save_urls(dir: &Path, map: &HashMap<String, String>) {
    let path = dir.join(URLS_FILE);
    let tmp = path.with_extension("json.tmp");
    let res = serde_json::to_vec(map)
        .map_err(std::io::Error::other)
        .and_then(|bytes| std::fs::write(&tmp, bytes))
        .and_then(|()| std::fs::rename(&tmp, &path));
    if let Err(e) = res {
        log::warn!("tiktok: couldn't save URL index: {e}");
    }
}

fn remember_url(dir: &Path, id: &str, url: &str) {
    let mut map = load_urls(dir);
    if map.get(id).map(String::as_str) == Some(url) {
        return;
    }
    map.insert(id.to_owned(), url.to_owned());
    save_urls(dir, &map);
}

fn url_for(dir: &Path, id: &str) -> String {
    load_urls(dir)
        .remove(id)
        .unwrap_or_else(|| format!("https://www.tiktok.com/@_/video/{id}"))
}

// ------------------------------------------------------------------ JSON parsing

fn extract_headers(fmt: &Value, root: &Value) -> Vec<(String, String)> {
    let obj = fmt
        .get("http_headers")
        .and_then(Value::as_object)
        .or_else(|| root.get("http_headers").and_then(Value::as_object));
    let mut out = Vec::new();
    if let Some(obj) = obj {
        for (k, v) in obj {
            if let Some(val) = v.as_str() {
                out.push((k.clone(), val.to_owned()));
            }
        }
    }
    if let Some(cookies) = fmt.get("cookies").and_then(Value::as_str).or_else(|| root.get("cookies").and_then(Value::as_str))
        && !cookies.is_empty()
        && !out.iter().any(|(k, _)| k.eq_ignore_ascii_case("cookie"))
    {
        out.push(("Cookie".to_owned(), cookies.to_owned()));
    }
    out
}

struct PickedFormat {
    url: String,
    headers: Vec<(String, String)>,
    codec: Codec,
    kbps: Option<u32>,
}

fn pick_format(root: &Value) -> Option<PickedFormat> {
    let mut best: Option<(i64, PickedFormat)> = None;
    if let Some(formats) = root.get("formats").and_then(Value::as_array) {
        for f in formats {
            let Some(url) = f.get("url").and_then(Value::as_str).filter(|u| u.starts_with("http")) else { continue };
            let ext = f.get("ext").and_then(Value::as_str).unwrap_or_default();
            let acodec = f.get("acodec").and_then(Value::as_str).unwrap_or_default();
            let vcodec = f.get("vcodec").and_then(Value::as_str).unwrap_or_default();
            let proto = f.get("protocol").and_then(Value::as_str).unwrap_or("https");
            if acodec == "none" || !matches!(proto, "http" | "https") {
                continue;
            }
            let audio_only = vcodec == "none" || matches!(ext, "m4a" | "mp3" | "aac");
            let codec = match ext {
                "mp3" => Codec::Mp3,
                "m4a" | "mp4" | "aac" => Codec::Aac,
                _ if acodec.starts_with("mp4a") => Codec::Aac,
                _ if acodec.starts_with("mp3") => Codec::Mp3,
                _ => continue,
            };
            let abr = f.get("abr").and_then(Value::as_f64).or_else(|| f.get("tbr").and_then(Value::as_f64)).unwrap_or(128.0);
            let height = f.get("height").and_then(Value::as_i64).unwrap_or(0);
            // Prefer audio-only streams first; for combined MP4s, prefer smaller video height
            // (faster download) while keeping full AAC audio.
            let score = if audio_only {
                10_000 + abr as i64
            } else {
                5_000 - height + (abr.min(500.0) as i64)
            };
            let kbps = (abr > 0.0 && audio_only).then_some(abr.round() as u32);
            if best.as_ref().is_none_or(|(b, _)| score > *b) {
                best = Some((score, PickedFormat { url: url.to_owned(), headers: extract_headers(f, root), codec, kbps }));
            }
        }
    }
    if let Some((_, picked)) = best {
        return Some(picked);
    }
    let url = root.get("url").and_then(Value::as_str).filter(|u| u.starts_with("http"))?.to_owned();
    let ext = root.get("ext").and_then(Value::as_str).unwrap_or("mp4");
    let codec = if ext == "mp3" { Codec::Mp3 } else { Codec::Aac };
    Some(PickedFormat { url, headers: extract_headers(root, root), codec, kbps: None })
}

fn is_generic_sound_name(s: &str) -> bool {
    let lower = s.to_lowercase();
    lower.starts_with("original sound") || lower.starts_with("nhạc nền") || lower.starts_with("âm thanh gốc")
}

fn clean_title(root: &Value) -> String {
    let raw = root
        .get("track")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_generic_sound_name(s))
        .or_else(|| root.get("title").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
        .or_else(|| root.get("description").and_then(Value::as_str).and_then(|d| d.lines().next()).map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("TikTok Audio");
    let single: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.chars().count() > 100 {
        format!("{}…", single.chars().take(100).collect::<String>())
    } else {
        single
    }
}

fn parse_track_and_stream(root: &Value, fallback_url: &str) -> Result<(Track, String, CachedStream)> {
    let id = root
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("TikTok video id missing"))?
        .to_owned();
    let webpage_url = root
        .get("webpage_url")
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("http"))
        .unwrap_or(fallback_url)
        .to_owned();
    let title = clean_title(root);
    let artist = root
        .get("artist")
        .and_then(Value::as_str)
        .or_else(|| root.get("creator").and_then(Value::as_str))
        .or_else(|| root.get("uploader").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("TikTok")
        .to_owned();
    let duration_f = root.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
    let duration = (duration_f > 0.0).then_some(duration_f.round() as u32);
    let duration_ms = (duration_f.max(0.0) * 1000.0).round() as u64;

    let mut thumbs = Vec::new();
    if let Some(u) = root.get("thumbnail").and_then(Value::as_str).filter(|s| s.starts_with("http")) {
        thumbs.push(Thumb { url: u.to_owned(), width: 540, height: 540 });
    }
    let PickedFormat { url, headers, codec, kbps } = pick_format(root).ok_or_else(|| anyhow::anyhow!("no playable TikTok audio stream found"))?;

    let track = Track {
        id: make_track_id(&id),
        title,
        artists: vec![Link { name: artist, id: None }],
        album: None,
        duration,
        thumbs,
        track_nr: None,
        plays: root.get("view_count").and_then(Value::as_u64),
        music_video: false,
        video: false,
        explicit: false,
        stands_for: None,
    };
    let stream = CachedStream {
        url,
        headers,
        duration_ms,
        kbps,
        codec,
        fetched_at: Instant::now(),
    };
    Ok((track, webpage_url, stream))
}

/// Parse a TikTok web page's `__UNIVERSAL_DATA_FOR_REHYDRATION__` JSON for photo slideshows
/// (`/photo/<id>`) and videos whose `music.playUrl` is directly embedded in the page.
fn parse_rehydration_html(html: &str, canonical_url: &str) -> Result<(Track, String, CachedStream)> {
    let json = crate::ytmapi::between(html, r#"<script id="__UNIVERSAL_DATA_FOR_REHYDRATION__" type="application/json">"#, "</script>")
        .ok_or_else(|| anyhow::anyhow!("TikTok page data not found"))?;
    let v: Value = serde_json::from_str(json)?;
    let item = &v["__DEFAULT_SCOPE__"]["webapp.video-detail"]["itemInfo"]["itemStruct"];
    let id = item
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("TikTok post id missing"))?;
    let music = &item["music"];
    let play_url = music
        .get("playUrl")
        .and_then(Value::as_str)
        .filter(|u| u.starts_with("http"))
        .ok_or_else(|| anyhow::anyhow!("TikTok photo post has no playable audio URL"))?
        .to_owned();

    let raw_title = music
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_generic_sound_name(s))
        .or_else(|| item.get("desc").and_then(Value::as_str).and_then(|d| d.lines().next()).map(str::trim).filter(|s| !s.is_empty()))
        .or_else(|| music.get("title").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("TikTok Audio");
    let single: String = raw_title.split_whitespace().collect::<Vec<_>>().join(" ");
    let title = if single.chars().count() > 100 { format!("{}…", single.chars().take(100).collect::<String>()) } else { single };

    let artist = music
        .get("authorName")
        .and_then(Value::as_str)
        .or_else(|| item.pointer("/author/nickname").and_then(Value::as_str))
        .or_else(|| item.pointer("/author/uniqueId").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("TikTok")
        .to_owned();

    let duration_s = music.get("duration").and_then(Value::as_u64).unwrap_or(0);
    let duration = (duration_s > 0).then_some(duration_s as u32);
    let duration_ms = duration_s * 1000;

    let thumb_url = music
        .get("coverLarge")
        .and_then(Value::as_str)
        .or_else(|| music.get("coverMedium").and_then(Value::as_str))
        .or_else(|| item.pointer("/imagePost/cover/imageURL/urlList/0").and_then(Value::as_str))
        .or_else(|| item.pointer("/video/cover").and_then(Value::as_str))
        .filter(|s| s.starts_with("http"));
    let thumbs = thumb_url
        .map(|u| vec![Thumb { url: u.to_owned(), width: 540, height: 540 }])
        .unwrap_or_default();

    let codec = match Codec::from_url(&play_url) {
        Codec::Unknown => Codec::Mp3,
        c => c,
    };
    let headers = vec![
        ("User-Agent".to_owned(), PAGE_UA.to_owned()),
        ("Referer".to_owned(), "https://www.tiktok.com/".to_owned()),
    ];
    let track = Track {
        id: make_track_id(id),
        title,
        artists: vec![Link { name: artist, id: None }],
        album: None,
        duration,
        thumbs,
        track_nr: None,
        plays: item.pointer("/stats/playCount").and_then(Value::as_u64),
        music_video: false,
        video: false,
        explicit: false,
        stands_for: None,
    };
    let stream = CachedStream {
        url: play_url,
        headers,
        duration_ms,
        kbps: Some(128),
        codec,
        fetched_at: Instant::now(),
    };
    Ok((track, canonical_url.to_owned(), stream))
}

async fn resolve_from_page(http: &reqwest::Client, url: &str) -> Result<(Track, String, CachedStream)> {
    let resp = http
        .get(url)
        .header("User-Agent", PAGE_UA)
        .timeout(Duration::from_secs(12))
        .send()
        .await
        .map_err(reqwest::Error::without_url)?
        .error_for_status()
        .map_err(reqwest::Error::without_url)?;
    let canonical = resp.url().as_str().split('?').next().unwrap_or(url).to_owned();
    let html = resp.text().await.map_err(reqwest::Error::without_url)?;
    parse_rehydration_html(&html, &canonical)
}

async fn resolve_any(http: &reqwest::Client, data_dir: &Path, url: &str, cancel: ytdlp::Cancel<'_>) -> Result<(Track, String, CachedStream)> {
    // yt-dlp supports TikTok photo slideshows when `/photo/` is rewritten to `/video/`.
    let normalized = url.replace("/photo/", "/video/");
    match ytdlp::extract_json(http, data_dir, &normalized, cancel).await {
        Ok(json) => parse_track_and_stream(&json, &normalized),
        Err(ytdlp_err) => resolve_from_page(http, url).await.map_err(|_| ytdlp_err),
    }
}

// ------------------------------------------------------------------ Public API

/// Resolve a pasted TikTok link into a playable `Track`, caching its direct stream URL
/// so immediate playback doesn't invoke `yt-dlp` twice.
pub async fn resolve_link(http: &reqwest::Client, data_dir: &Path, url: &str) -> Result<Track> {
    let (track, canonical, stream) = resolve_any(http, data_dir, url, &|| false).await.context("failed to read TikTok link")?;
    if let Some(vid) = video_id(&track.id) {
        remember_url(data_dir, vid, &canonical);
        cache_stream(vid.to_owned(), stream);
    }
    Ok(track)
}

async fn fetch_bytes(http: &reqwest::Client, stream: &CachedStream) -> Result<Vec<u8>> {
    let mut req = http.get(&stream.url).timeout(DOWNLOAD_TIMEOUT);
    for (k, v) in &stream.headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let mut resp = req.send().await.map_err(reqwest::Error::without_url)?.error_for_status().map_err(reqwest::Error::without_url)?;
    let reserve = resp.content_length().map(|n| (n as usize).min(MAX_BYTES)).unwrap_or(0);
    let mut buf = Vec::with_capacity(reserve);
    while let Some(chunk) = resp.chunk().await.map_err(reqwest::Error::without_url)? {
        ensure!(buf.len() + chunk.len() <= MAX_BYTES, "TikTok media is too large");
        buf.extend_from_slice(&chunk);
    }
    ensure!(!buf.is_empty(), "empty TikTok audio response");
    Ok(buf)
}

/// Download a TikTok track's audio into an in-memory `Shared` buffer (instant seeking & replay).
pub async fn open_stream(http: &reqwest::Client, data_dir: &Path, vid: &str, cancel: ytdlp::Cancel<'_>) -> Result<Arc<Shared>> {
    for attempt in 0..2 {
        let cached = if attempt == 0 {
            STREAM_CACHE
                .lock()
                .unwrap()
                .get(vid)
                .filter(|s| s.fetched_at.elapsed() < CACHE_TTL)
                .cloned()
        } else {
            None
        };
        let stream = match cached {
            Some(s) => s,
            None => {
                let page_url = url_for(data_dir, vid);
                let (_, canonical, s) = resolve_any(http, data_dir, &page_url, cancel).await?;
                remember_url(data_dir, vid, &canonical);
                cache_stream(vid.to_owned(), s.clone());
                s
            }
        };
        match fetch_bytes(http, &stream).await {
            Ok(bytes) => {
                let kbps = stream.kbps.or(Some(128));
                let shared = Shared::from_bytes(bytes, stream.duration_ms, None);
                shared.set_info(StreamInfo::new(stream.codec, None, kbps, Origin::TikTok));
                return Ok(shared);
            }
            Err(e) if attempt == 0 => {
                log::info!("tiktok: cached stream failed for {vid} ({e:#}), refreshing");
                STREAM_CACHE.lock().unwrap().remove(vid);
            }
            Err(e) => return Err(e),
        }
    }
    bail!("couldn't load TikTok audio")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn id_helpers_round_trip() {
        assert_eq!(make_track_id("7321456789"), "tiktok_7321456789");
        assert!(is_track("tiktok_7321456789"));
        assert_eq!(video_id("tiktok_7321456789"), Some("7321456789"));
        assert!(!is_track("dQw4w9WgXcQ"));
        assert!(!is_track("soundcloud_12345"));
    }

    #[test]
    fn parses_tiktok_metadata_and_prefers_audio_only() {
        let v = json!({
            "id": "7321456789",
            "webpage_url": "https://www.tiktok.com/@dj/video/7321456789",
            "title": "Remix cực cháy #fyp",
            "uploader": "DJ Remix",
            "duration": 38.4,
            "thumbnail": "https://p16.tiktokcdn.com/thumb.jpg",
            "formats": [
                { "url": "https://cdn/1080p.mp4", "ext": "mp4", "acodec": "mp4a.40.2", "vcodec": "h264", "height": 1080, "abr": 128.0 },
                { "url": "https://cdn/540p.mp4", "ext": "mp4", "acodec": "mp4a.40.2", "vcodec": "h264", "height": 540, "abr": 128.0 },
                { "url": "https://cdn/audio.m4a", "ext": "m4a", "acodec": "mp4a.40.2", "vcodec": "none", "abr": 128.0 }
            ]
        });
        let (track, canonical, stream) = parse_track_and_stream(&v, "").unwrap();
        assert_eq!(track.id, "tiktok_7321456789");
        assert_eq!(track.title, "Remix cực cháy #fyp");
        assert_eq!(track.artists[0].name, "DJ Remix");
        assert_eq!(track.duration, Some(38));
        assert_eq!(canonical, "https://www.tiktok.com/@dj/video/7321456789");
        assert_eq!(stream.url, "https://cdn/audio.m4a");
        assert_eq!(stream.codec, Codec::Aac);
    }

    #[test]
    fn parses_tiktok_photo_rehydration_html() {
        let html = r#"<html><script id="__UNIVERSAL_DATA_FOR_REHYDRATION__" type="application/json">{"__DEFAULT_SCOPE__":{"webapp.video-detail":{"itemInfo":{"itemStruct":{"id":"7400000000000000001","desc":"Photo slideshow vibes","author":{"nickname":"PhotoUser"},"music":{"title":"Chill Track","authorName":"DJ Photo","duration":42,"playUrl":"https://sf16.tiktokcdn.com/track.mp3","coverLarge":"https://p16.tiktokcdn.com/cover.jpg"},"stats":{"playCount":12345}}}}}}</script></html>"#;
        let (track, canonical, stream) = parse_rehydration_html(html, "https://www.tiktok.com/@photouser/photo/7400000000000000001").unwrap();
        assert_eq!(track.id, "tiktok_7400000000000000001");
        assert_eq!(track.title, "Chill Track");
        assert_eq!(track.artists[0].name, "DJ Photo");
        assert_eq!(track.duration, Some(42));
        assert_eq!(canonical, "https://www.tiktok.com/@photouser/photo/7400000000000000001");
        assert_eq!(stream.url, "https://sf16.tiktokcdn.com/track.mp3");
        assert_eq!(stream.codec, Codec::Mp3);
    }
}
