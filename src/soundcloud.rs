//! SoundCloud API v2 client: search, playlists, artist profiles, related tracks,
//! URL resolution, and audio stream extraction (progressive MP3 and fMP4/MP3 HLS).
//!
//! A public `client_id` is extracted from SoundCloud's web app JS bundles on first use
//! and refreshed automatically if an API call is rejected (HTTP 401/403).

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use serde_json::Value;
use tokio::sync::RwLock;

use crate::backend::{ArtistPage, Collection, LinkTo, SearchResults};
use crate::model::{Card, Link, Target, Thumb, Track};
use crate::quality::Codec;
use crate::ytm::Scope;

const API_BASE: &str = "https://api-v2.soundcloud.com";
const WEB_BASE: &str = "https://soundcloud.com";
pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
const STREAM_TIMEOUT: Duration = Duration::from_secs(10);

const TRACK_PREFIX: &str = "soundcloud_";
const PLAYLIST_PREFIX: &str = "sc_playlist_";
const USER_PREFIX: &str = "sc_user_";
const VAULT_KEY: &str = "soundcloud-oauth";

/// Cached `client_id` shared across requests; cleared and refetched on HTTP 401/403.
static CLIENT_ID: LazyLock<RwLock<Option<String>>> = LazyLock::new(|| RwLock::new(None));
/// Optional signed-in SoundCloud OAuth token (stored encrypted in the OS credential vault).
static OAUTH_TOKEN: LazyLock<std::sync::RwLock<Option<String>>> = LazyLock::new(|| std::sync::RwLock::new(None));

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SoundCloudAccount {
    pub id: u64,
    pub username: String,
    pub avatar: Option<String>,
}

/// Extract a clean SoundCloud `oauth_token` from a raw token, an `OAuth ...` header, or a
/// full `Cookie` header containing `oauth_token=...`.
pub fn parse_oauth_token(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val = if let Some(found) = trimmed.split(';').find_map(|part| {
        let (k, v) = part.trim().split_once('=')?;
        k.trim().eq_ignore_ascii_case("oauth_token").then_some(v.trim())
    }) {
        found
    } else if let Some(rest) = trimmed.strip_prefix("OAuth ").or_else(|| trimmed.strip_prefix("oauth ")) {
        rest.trim()
    } else {
        trimmed
    };
    let clean = val.trim_matches('"').trim();
    (!clean.is_empty() && !clean.chars().any(char::is_control)).then(|| clean.to_owned())
}

/// Load any saved SoundCloud OAuth token from the OS vault into memory at startup.
pub fn init_auth(data_dir: &std::path::Path) -> bool {
    let token = crate::vault::get(VAULT_KEY, data_dir)
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|s| parse_oauth_token(&s));
    let has = token.is_some();
    *OAUTH_TOKEN.write().unwrap() = token;
    has
}

/// Persist (or clear) the SoundCloud OAuth token in the OS vault and memory.
pub fn set_oauth_token(data_dir: &std::path::Path, token: Option<String>) {
    let clean = token.and_then(|t| parse_oauth_token(&t));
    match &clean {
        Some(t) => {
            if let Err(e) = crate::vault::set(VAULT_KEY, data_dir, t.as_bytes()) {
                log::warn!("soundcloud: couldn't save token in vault: {e:#}");
            }
        }
        None => crate::vault::delete(VAULT_KEY, data_dir),
    }
    *OAUTH_TOKEN.write().unwrap() = clean;
}

pub fn has_auth() -> bool {
    OAUTH_TOKEN.read().unwrap().is_some()
}

fn current_oauth() -> Option<String> {
    OAUTH_TOKEN.read().unwrap().clone()
}

// ------------------------------------------------------------------ ID helpers

pub fn is_track(id: &str) -> bool {
    track_id(id).is_some()
}

pub fn track_id(id: &str) -> Option<u64> {
    id.strip_prefix(TRACK_PREFIX)?.parse().ok()
}

pub fn make_track_id(id: u64) -> String {
    format!("{TRACK_PREFIX}{id}")
}

pub fn is_playlist(id: &str) -> bool {
    playlist_id(id).is_some()
}

pub fn playlist_id(id: &str) -> Option<u64> {
    id.strip_prefix(PLAYLIST_PREFIX)?.parse().ok()
}

pub fn make_playlist_id(id: u64) -> String {
    format!("{PLAYLIST_PREFIX}{id}")
}

pub fn is_user(id: &str) -> bool {
    user_id(id).is_some()
}

pub fn user_id(id: &str) -> Option<u64> {
    id.strip_prefix(USER_PREFIX)?.parse().ok()
}

pub fn make_user_id(id: u64) -> String {
    format!("{USER_PREFIX}{id}")
}

// ------------------------------------------------------------------ Saved playlists

const SAVED_FILE: &str = "soundcloud-playlists.json";

/// Load SoundCloud playlists saved to the local library.
pub fn load_saved_playlists(dir: &std::path::Path) -> Vec<Card> {
    std::fs::read(dir.join(SAVED_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Persist SoundCloud playlists saved to the local library.
pub fn save_saved_playlists(dir: &std::path::Path, cards: &[Card]) {
    let path = dir.join(SAVED_FILE);
    let tmp = path.with_extension("json.tmp");
    let res = serde_json::to_vec(cards)
        .map_err(std::io::Error::other)
        .and_then(|bytes| std::fs::write(&tmp, bytes))
        .and_then(|()| std::fs::rename(&tmp, &path));
    if let Err(e) = res {
        log::warn!("soundcloud: couldn't save playlists: {e}");
    }
}

/// Build a library/sidebar card from a loaded SoundCloud playlist.
pub fn card_from_collection(c: &Collection) -> Card {
    Card {
        title: c.title.clone(),
        subtitle: c.byline(),
        thumbs: c.thumbs.clone(),
        target: Target::Playlist(c.id.clone()),
        round: false,
        links: c.artists.clone(),
        album: None,
    }
}

// ------------------------------------------------------------------ client_id

async fn get_client_id(http: &reqwest::Client, force_refresh: bool) -> Result<String> {
    if !force_refresh
        && let Some(cid) = CLIENT_ID.read().await.as_ref()
    {
        return Ok(cid.clone());
    }
    let mut guard = CLIENT_ID.write().await;
    if !force_refresh && let Some(cid) = guard.as_ref() {
        return Ok(cid.clone());
    }
    let cid = fetch_client_id(http).await?;
    *guard = Some(cid.clone());
    Ok(cid)
}

async fn fetch_client_id(http: &reqwest::Client) -> Result<String> {
    let html = http
        .get(WEB_BASE)
        .header("User-Agent", UA)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .context("failed to reach SoundCloud")?
        .error_for_status()?
        .text()
        .await?;

    let scripts = extract_script_urls(&html);
    ensure!(!scripts.is_empty(), "no SoundCloud script bundles found");

    // Fetch bundles concurrently in reverse order (the bundle holding `client_id` is near
    // the end), in small batches so startup takes <1 s instead of waiting sequentially.
    let rev: Vec<String> = scripts.into_iter().rev().collect();
    for batch in rev.chunks(4) {
        let futs = batch.iter().map(|url| async move {
            let resp = http.get(url).header("User-Agent", UA).timeout(REQUEST_TIMEOUT).send().await.ok()?;
            let js = resp.error_for_status().ok()?.text().await.ok()?;
            extract_client_id_from_js(&js)
        });
        if let Some(cid) = futures_util::future::join_all(futs).await.into_iter().flatten().next() {
            log::info!("soundcloud: acquired client_id");
            return Ok(cid);
        }
    }
    bail!("could not find SoundCloud client_id")
}

fn extract_script_urls(html: &str) -> Vec<String> {
    const PREFIX: &str = "https://a-v2.sndcdn.com/assets/";
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(pos) = rest.find(PREFIX) {
        let from = &rest[pos..];
        let end = from.find(['"', '\'', ' ', '<', '>']).unwrap_or(from.len());
        let candidate = &from[..end];
        if candidate.ends_with(".js") {
            out.push(candidate.to_owned());
        }
        rest = &from[end..];
    }
    out
}

fn extract_client_id_from_js(js: &str) -> Option<String> {
    for needle in ["client_id:\"", "client_id=\"", "client_id:'", "client_id="] {
        let mut rest = js;
        while let Some(pos) = rest.find(needle) {
            let after = &rest[pos + needle.len()..];
            let end = after.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(after.len());
            let candidate = &after[..end];
            if (20..=48).contains(&candidate.len()) {
                return Some(candidate.to_owned());
            }
            rest = &after[end..];
        }
    }
    None
}

/// Calls a SoundCloud API v2 URL, appending `client_id` (and `Authorization: OAuth` when
/// signed in) and retrying once with a fresh `client_id` on HTTP 401/403.
async fn api_get_json_opts(http: &reqwest::Client, url: &str, require_auth: bool) -> Result<Value> {
    let oauth = current_oauth();
    if require_auth && oauth.is_none() {
        bail!("Not signed in to SoundCloud");
    }
    let mut force = false;
    let mut use_oauth = oauth.is_some();
    for attempt in 0..3 {
        let cid = get_client_id(http, force).await?;
        let sep = if url.contains('?') { '&' } else { '?' };
        let full = format!("{url}{sep}client_id={cid}");
        let mut req = http
            .get(&full)
            .header("User-Agent", UA)
            .header("Accept", "application/json")
            .timeout(REQUEST_TIMEOUT);
        if use_oauth && let Some(ref token) = oauth {
            req = req.header("Authorization", format!("OAuth {token}"));
        }
        let resp = req.send().await.map_err(reqwest::Error::without_url)?;
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            if attempt == 0 {
                log::info!("soundcloud: HTTP {status}, refreshing client_id");
                force = true;
                continue;
            }
            // If an expired OAuth token broke a public endpoint, fall back to unauthenticated
            // so browsing/playback keeps working cleanly.
            if attempt == 1 && use_oauth && !require_auth {
                log::warn!("soundcloud: OAuth token rejected on public endpoint, falling back to guest");
                use_oauth = false;
                force = false;
                continue;
            }
        }
        let resp = resp.error_for_status().map_err(reqwest::Error::without_url)?;
        return Ok(resp.json().await.map_err(reqwest::Error::without_url)?);
    }
    bail!("SoundCloud request unauthorized")
}

async fn api_get_json(http: &reqwest::Client, url: &str) -> Result<Value> {
    api_get_json_opts(http, url, false).await
}

async fn api_mutate(http: &reqwest::Client, method: reqwest::Method, url: &str) -> Result<()> {
    let token = current_oauth().ok_or_else(|| anyhow::anyhow!("Not signed in to SoundCloud"))?;
    let mut force = false;
    for attempt in 0..2 {
        let cid = get_client_id(http, force).await?;
        let sep = if url.contains('?') { '&' } else { '?' };
        let full = format!("{url}{sep}client_id={cid}");
        let resp = http
            .request(method.clone(), &full)
            .header("User-Agent", UA)
            .header("Accept", "application/json")
            .header("Authorization", format!("OAuth {token}"))
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        let status = resp.status();
        if (status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN) && attempt == 0 {
            force = true;
            continue;
        }
        resp.error_for_status().map_err(reqwest::Error::without_url)?;
        return Ok(());
    }
    bail!("SoundCloud request unauthorized")
}

// ------------------------------------------------------------------ Account & Likes

/// Verify the current SoundCloud OAuth token and return the signed-in user's profile.
pub async fn me(http: &reqwest::Client) -> Result<SoundCloudAccount> {
    let v = api_get_json_opts(http, &format!("{API_BASE}/me"), true).await?;
    let id = v.get("id").and_then(Value::as_u64).ok_or_else(|| anyhow::anyhow!("SoundCloud account id missing"))?;
    let username = v
        .get("username")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("SoundCloud")
        .to_owned();
    let avatar = v.get("avatar_url").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    Ok(SoundCloudAccount { id, username, avatar })
}

/// Fetch the signed-in user's liked SoundCloud tracks.
pub async fn my_likes(http: &reqwest::Client, limit: usize) -> Result<Vec<Track>> {
    let v = api_get_json_opts(http, &format!("{API_BASE}/me/track_likes?limit={limit}&linked_partitioning=1"), true).await?;
    Ok(v.get("collection")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("track").and_then(parse_track).or_else(|| parse_track(item)))
                .collect()
        })
        .unwrap_or_default())
}

/// Fetch the signed-in user's SoundCloud playlists (including private playlists).
pub async fn my_playlists(http: &reqwest::Client, user_id: u64) -> Result<Vec<Card>> {
    let v = api_get_json_opts(http, &format!("{API_BASE}/users/{user_id}/playlists_without_albums?limit=40&linked_partitioning=1"), true).await?;
    Ok(v.get("collection")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_playlist_card).collect())
        .unwrap_or_default())
}

/// Fetch the signed-in user's Following stream (recent tracks & reposts from followed artists).
pub async fn my_stream(http: &reqwest::Client, limit: usize) -> Result<Vec<Track>> {
    let v = api_get_json_opts(http, &format!("{API_BASE}/stream?limit={limit}&linked_partitioning=1"), true).await?;
    let mut seen = std::collections::HashSet::new();
    Ok(v.get("collection")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("track").and_then(parse_track))
                .filter(|t| seen.insert(t.id.clone()))
                .collect()
        })
        .unwrap_or_default())
}

/// Like or unlike a SoundCloud track on the signed-in user's account.
pub async fn set_like(http: &reqwest::Client, user_id: u64, track_id: u64, like: bool) -> Result<()> {
    let method = if like { reqwest::Method::PUT } else { reqwest::Method::DELETE };
    api_mutate(http, method, &format!("{API_BASE}/users/{user_id}/track_likes/{track_id}")).await
}

// ------------------------------------------------------------------ JSON mapping

fn artwork_thumbs(artwork_url: Option<&str>, avatar_url: Option<&str>) -> Vec<Thumb> {
    let raw = artwork_url.filter(|s| !s.is_empty()).or_else(|| avatar_url.filter(|s| !s.is_empty()));
    let Some(raw) = raw else { return Vec::new() };
    if raw.contains("-large.") {
        vec![
            Thumb { url: raw.replace("-large.", "-t300x300."), width: 300, height: 300 },
            Thumb { url: raw.replace("-large.", "-t500x500."), width: 500, height: 500 },
        ]
    } else {
        vec![Thumb { url: raw.to_owned(), width: 500, height: 500 }]
    }
}

fn parse_track(v: &Value) -> Option<Track> {
    let id = v.get("id")?.as_u64()?;
    let title = v.get("title")?.as_str()?.trim().to_owned();
    if title.is_empty() {
        return None;
    }
    let user = v.get("user");
    let artist_name = user
        .and_then(|u| u.get("username"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("SoundCloud")
        .to_owned();
    let artist_id = user.and_then(|u| u.get("id")).and_then(Value::as_u64).map(make_user_id);
    let duration_ms = v.get("duration").and_then(Value::as_u64).or_else(|| v.get("full_duration").and_then(Value::as_u64));
    let duration = duration_ms.map(|ms| (ms / 1000) as u32).filter(|&d| d > 0);
    let artwork = v.get("artwork_url").and_then(Value::as_str);
    let avatar = user.and_then(|u| u.get("avatar_url")).and_then(Value::as_str);
    let plays = v.get("playback_count").and_then(Value::as_u64);

    Some(Track {
        id: make_track_id(id),
        title,
        artists: vec![Link { name: artist_name, id: artist_id }],
        album: None,
        duration,
        thumbs: artwork_thumbs(artwork, avatar),
        track_nr: None,
        plays,
        music_video: false,
        video: false,
        explicit: false,
        stands_for: None,
    })
}

fn parse_playlist_card(v: &Value) -> Option<Card> {
    let id = v.get("id")?.as_u64()?;
    let title = v.get("title")?.as_str()?.trim().to_owned();
    if title.is_empty() {
        return None;
    }
    let user = v.get("user");
    let author = user.and_then(|u| u.get("username")).and_then(Value::as_str).unwrap_or_default().trim().to_owned();
    let author_id = user.and_then(|u| u.get("id")).and_then(Value::as_u64).map(make_user_id);
    let count = v.get("track_count").and_then(Value::as_u64);
    let subtitle = match (author.is_empty(), count) {
        (false, Some(n)) => format!("{author} • {}", crate::tr!("status-songs", count = n)),
        (false, None) => author.clone(),
        (true, Some(n)) => crate::tr!("status-songs", count = n),
        (true, None) => "SoundCloud".to_owned(),
    };
    let artwork = v
        .get("artwork_url")
        .and_then(Value::as_str)
        .or_else(|| v.get("tracks").and_then(Value::as_array).and_then(|a| a.first()).and_then(|t| t.get("artwork_url")).and_then(Value::as_str));
    let avatar = user.and_then(|u| u.get("avatar_url")).and_then(Value::as_str);
    let links = if !author.is_empty() { vec![Link { name: author, id: author_id }] } else { Vec::new() };

    Some(Card {
        title,
        subtitle,
        thumbs: artwork_thumbs(artwork, avatar),
        target: Target::Playlist(make_playlist_id(id)),
        round: false,
        links,
        album: None,
    })
}

fn parse_user_card(v: &Value) -> Option<Card> {
    let id = v.get("id")?.as_u64()?;
    let name = v.get("username")?.as_str()?.trim().to_owned();
    if name.is_empty() {
        return None;
    }
    let followers = v.get("followers_count").and_then(Value::as_u64);
    let subtitle = match followers {
        Some(n) if n > 0 => format!("SoundCloud • {n}"),
        _ => "SoundCloud".to_owned(),
    };
    let avatar = v.get("avatar_url").and_then(Value::as_str);

    Some(Card {
        title: name,
        subtitle,
        thumbs: artwork_thumbs(avatar, None),
        target: Target::Artist(make_user_id(id)),
        round: true,
        links: Vec::new(),
        album: None,
    })
}

/// Strips `client_id` from a SoundCloud `next_href` URL so `api_get_json` always attaches
/// the current valid `client_id`.
fn clean_next_href(href: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(href).ok()?;
    if url.host_str() != Some("api-v2.soundcloud.com") {
        return None;
    }
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| k != "client_id")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    url.query_pairs_mut().clear().extend_pairs(pairs);
    Some(url.into())
}

// ------------------------------------------------------------------ Discover / Home

#[derive(Clone, Copy, Debug)]
pub struct DiscoverGenre {
    pub key: &'static str,
    pub label: &'static str,
    chart_slug: Option<&'static str>,
    track_query: &'static str,
    playlist_query: &'static str,
}

pub const DISCOVER_GENRES: &[DiscoverGenre] = &[
    DiscoverGenre { key: "all-music", label: "All music", chart_slug: Some("soundcloud:genres:all-music"), track_query: "trending music", playlist_query: "top hits playlist" },
    DiscoverGenre { key: "v-pop", label: "V-Pop", chart_slug: None, track_query: "vpop nhac viet", playlist_query: "nhac viet chill vpop" },
    DiscoverGenre { key: "lofi", label: "Lo-Fi & Chill", chart_slug: None, track_query: "lofi chill beats", playlist_query: "lofi chill study" },
    DiscoverGenre { key: "electronic", label: "Electronic", chart_slug: Some("soundcloud:genres:electronic"), track_query: "electronic edm", playlist_query: "electronic edm mix" },
    DiscoverGenre { key: "hiphoprap", label: "Hip-Hop & Rap", chart_slug: Some("soundcloud:genres:hiphoprap"), track_query: "hip hop rap", playlist_query: "hip hop rap playlist" },
    DiscoverGenre { key: "pop", label: "Pop", chart_slug: Some("soundcloud:genres:pop"), track_query: "pop hits", playlist_query: "pop hits mix" },
    DiscoverGenre { key: "rbsoul", label: "R&B & Soul", chart_slug: Some("soundcloud:genres:rbsoul"), track_query: "r&b soul chill", playlist_query: "r&b soul vibes" },
    DiscoverGenre { key: "indie", label: "Indie", chart_slug: Some("soundcloud:genres:indie"), track_query: "indie chill", playlist_query: "indie playlist" },
    DiscoverGenre { key: "rock", label: "Rock", chart_slug: Some("soundcloud:genres:rock"), track_query: "rock alternative", playlist_query: "rock classics mix" },
    DiscoverGenre { key: "remix", label: "Remix", chart_slug: None, track_query: "remix vinahouse mashup", playlist_query: "remix mashup non stop" },
];

#[derive(Clone, Debug, Default)]
pub struct SoundCloudHome {
    pub genre: String,
    pub account: Option<SoundCloudAccount>,
    /// Recent tracks from followed artists (signed in, `all-music`).
    pub stream: Vec<Track>,
    /// Tracks liked on the signed-in SoundCloud account (`all-music`).
    pub likes: Vec<Track>,
    /// Playlists owned by the signed-in SoundCloud account, including private ones.
    pub my_playlists: Vec<Card>,
    pub trending: Vec<Track>,
    pub fresh: Vec<Track>,
    pub playlists: Vec<Card>,
    pub artists: Vec<Card>,
}

fn parse_chart_tracks(v: &Value) -> Vec<Track> {
    v.get("collection")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("track").and_then(parse_track).or_else(|| parse_track(item)))
                .collect()
        })
        .unwrap_or_default()
}

fn parse_mixed_selection_playlists(v: &Value) -> Vec<Card> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let Some(shelves) = v.get("collection").and_then(Value::as_array) else { return out };
    for shelf in shelves {
        let Some(items) = shelf.pointer("/items/collection").and_then(Value::as_array) else { continue };
        for item in items {
            if let Some(id) = item.get("id").and_then(Value::as_u64)
                && seen.insert(id)
                && let Some(card) = parse_playlist_card(item)
            {
                out.push(card);
            }
        }
    }
    out
}

fn unique_artists_from_tracks(tracks: &[Track]) -> Vec<Card> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for t in tracks {
        let Some(a) = t.artists.first() else { continue };
        let Some(id) = a.id.as_ref() else { continue };
        if !seen.insert(id.clone()) {
            continue;
        }
        out.push(Card {
            title: a.name.clone(),
            subtitle: "SoundCloud".to_owned(),
            thumbs: t.thumbs.clone(),
            target: Target::Artist(id.clone()),
            round: true,
            links: Vec::new(),
            album: None,
        });
        if out.len() >= 14 {
            break;
        }
    }
    out
}

fn encode_q(q: &str) -> String {
    url::form_urlencoded::byte_serialize(q.as_bytes()).collect()
}

/// Fetch SoundCloud Discover / Home content for `genre_key` (e.g. `"all-music"`, `"v-pop"`).
pub async fn discover(http: &reqwest::Client, genre_key: &str) -> Result<SoundCloudHome> {
    let g = DISCOVER_GENRES.iter().find(|g| g.key == genre_key).unwrap_or(&DISCOVER_GENRES[0]);
    // Warm `client_id` once so parallel requests below share the cached read lock.
    let _ = get_client_id(http, false).await?;

    // When signed in on the main tab, also fetch the user's personalized stream, likes, and playlists.
    let (account, stream, likes, my_playlists) = if has_auth() && g.key == "all-music" {
        match me(http).await {
            Ok(acc) => {
                let (st_res, lk_res, pl_res) = tokio::join!(my_stream(http, 20), my_likes(http, 24), my_playlists(http, acc.id));
                (Some(acc), st_res.unwrap_or_default(), lk_res.unwrap_or_default(), pl_res.unwrap_or_default())
            }
            Err(e) => {
                log::warn!("soundcloud: signed-in /me failed ({e:#})");
                (None, Vec::new(), Vec::new(), Vec::new())
            }
        }
    } else if has_auth() {
        (me(http).await.ok(), Vec::new(), Vec::new(), Vec::new())
    } else {
        (None, Vec::new(), Vec::new(), Vec::new())
    };

    let (mut trending, mut fresh, mut playlists, mut artists) = if let Some(slug) = g.chart_slug {
        let trend_url = format!("{API_BASE}/charts?kind=trending&genre={slug}&limit=20&linked_partitioning=1");
        let top_url = format!("{API_BASE}/charts?kind=top&genre={slug}&limit=20&linked_partitioning=1");
        let pl_url = if g.key == "all-music" {
            format!("{API_BASE}/mixed-selections?variant_ids=")
        } else {
            format!("{API_BASE}/search/playlists?q={}&limit=16", encode_q(g.playlist_query))
        };
        let (trend_res, top_res, pl_res) = tokio::join!(
            api_get_json(http, &trend_url),
            api_get_json(http, &top_url),
            api_get_json(http, &pl_url),
        );
        let mut trending = trend_res.ok().map(|v| parse_chart_tracks(&v)).unwrap_or_default();
        let top = top_res.ok().map(|v| parse_chart_tracks(&v)).unwrap_or_default();
        let fresh: Vec<Track> = if trending.is_empty() {
            trending = top;
            Vec::new()
        } else {
            let seen: std::collections::HashSet<&str> = trending.iter().map(|t| t.id.as_str()).collect();
            top.into_iter().filter(|t| !seen.contains(t.id.as_str())).collect()
        };
        let playlists = pl_res
            .ok()
            .map(|v| {
                if g.key == "all-music" {
                    parse_mixed_selection_playlists(&v)
                } else {
                    v.get("collection")
                        .and_then(Value::as_array)
                        .map(|arr| arr.iter().filter_map(parse_playlist_card).collect())
                        .unwrap_or_default()
                }
            })
            .unwrap_or_default();
        (trending, fresh, playlists, Vec::new())
    } else {
        let tracks_url = format!("{API_BASE}/search/tracks?q={}&limit=28", encode_q(g.track_query));
        let pl_url = format!("{API_BASE}/search/playlists?q={}&limit=16", encode_q(g.playlist_query));
        let users_url = format!("{API_BASE}/search/users?q={}&limit=12", encode_q(g.track_query));
        let (tracks_res, pl_res, users_res) = tokio::join!(
            api_get_json(http, &tracks_url),
            api_get_json(http, &pl_url),
            api_get_json(http, &users_url),
        );
        let all_tracks: Vec<Track> = tracks_res
            .ok()
            .and_then(|v| v.get("collection").and_then(Value::as_array).cloned())
            .map(|arr| arr.iter().filter_map(parse_track).collect())
            .unwrap_or_default();
        let split = all_tracks.len().min(16);
        let (trending, fresh) = (all_tracks[..split].to_vec(), all_tracks[split..].to_vec());
        let playlists: Vec<Card> = pl_res
            .ok()
            .and_then(|v| v.get("collection").and_then(Value::as_array).cloned())
            .map(|arr| arr.iter().filter_map(parse_playlist_card).collect())
            .unwrap_or_default();
        let artists: Vec<Card> = users_res
            .ok()
            .and_then(|v| v.get("collection").and_then(Value::as_array).cloned())
            .map(|arr| arr.iter().filter_map(parse_user_card).collect())
            .unwrap_or_default();
        (trending, fresh, playlists, artists)
    };

    // Fallback to search if SoundCloud charts/mixed-selections returned empty in a region.
    if trending.is_empty() && fresh.is_empty() {
        let url = format!("{API_BASE}/search/tracks?q={}&limit=24", encode_q(g.track_query));
        if let Ok(v) = api_get_json(http, &url).await {
            let all: Vec<Track> = v.get("collection").and_then(Value::as_array).map(|a| a.iter().filter_map(parse_track).collect()).unwrap_or_default();
            let split = all.len().min(16);
            trending = all[..split].to_vec();
            fresh = all[split..].to_vec();
        }
    }
    if playlists.is_empty() {
        let url = format!("{API_BASE}/search/playlists?q={}&limit=16", encode_q(g.playlist_query));
        if let Ok(v) = api_get_json(http, &url).await {
            playlists = v.get("collection").and_then(Value::as_array).map(|a| a.iter().filter_map(parse_playlist_card).collect()).unwrap_or_default();
        }
    }
    if artists.is_empty() {
        artists = unique_artists_from_tracks(if !trending.is_empty() { &trending } else { &fresh });
    }
    ensure!(!trending.is_empty() || !fresh.is_empty() || !playlists.is_empty() || !stream.is_empty() || !likes.is_empty(), "SoundCloud discover returned no items");

    Ok(SoundCloudHome {
        genre: g.key.to_owned(),
        account,
        stream,
        likes,
        my_playlists,
        trending,
        fresh,
        playlists,
        artists,
    })
}

// ------------------------------------------------------------------ Search

pub async fn search(http: &reqwest::Client, query: String) -> Result<SearchResults> {
    let encoded: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
    let tracks_url = format!("{API_BASE}/search/tracks?q={encoded}&limit=25");
    let playlists_url = format!("{API_BASE}/search/playlists?q={encoded}&limit=10");
    let users_url = format!("{API_BASE}/search/users?q={encoded}&limit=10");

    let (tracks_res, playlists_res, users_res) = tokio::join!(
        api_get_json(http, &tracks_url),
        api_get_json(http, &playlists_url),
        api_get_json(http, &users_url),
    );

    let tracks_json = tracks_res?;
    let tracks: Vec<Track> = tracks_json
        .get("collection")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_track).collect())
        .unwrap_or_default();
    let tracks_more = tracks_json.get("next_href").and_then(Value::as_str).and_then(clean_next_href);

    let playlists: Vec<Card> = playlists_res
        .ok()
        .and_then(|v| v.get("collection").and_then(Value::as_array).cloned())
        .map(|arr| arr.iter().filter_map(parse_playlist_card).collect())
        .unwrap_or_default();

    let artists: Vec<Card> = users_res
        .ok()
        .and_then(|v| v.get("collection").and_then(Value::as_array).cloned())
        .map(|arr| arr.iter().filter_map(parse_user_card).collect())
        .unwrap_or_default();

    Ok(SearchResults {
        query,
        scope: Scope::SoundCloud,
        top: None,
        spelling: None,
        tracks,
        tracks_more,
        tracks_more_loading: false,
        videos: Vec::new(),
        videos_more: None,
        videos_more_loading: false,
        albums: Vec::new(),
        all_artists: artists.clone(),
        all_albums: Vec::new(),
        all_playlists: playlists.clone(),
        artists,
        playlists,
        community: Vec::new(),
        podcasts: Vec::new(),
        episodes: Vec::new(),
    })
}

pub async fn search_more(http: &reqwest::Client, next_href: &str) -> Result<(Vec<Track>, Option<String>)> {
    let url = clean_next_href(next_href).ok_or_else(|| anyhow::anyhow!("invalid SoundCloud continuation URL"))?;
    let json = api_get_json(http, &url).await?;
    let tracks: Vec<Track> = json
        .get("collection")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_track).collect())
        .unwrap_or_default();
    let next = json.get("next_href").and_then(Value::as_str).and_then(clean_next_href);
    Ok((tracks, next))
}

// ------------------------------------------------------------------ Playlist, Artist, Related

pub async fn playlist(http: &reqwest::Client, id: u64) -> Result<Collection> {
    let json = api_get_json(http, &format!("{API_BASE}/playlists/{id}")).await?;
    let title = json.get("title").and_then(Value::as_str).unwrap_or("SoundCloud Playlist").trim().to_owned();
    let user = json.get("user");
    let author = user.and_then(|u| u.get("username")).and_then(Value::as_str).unwrap_or_default().trim().to_owned();
    let author_id = user.and_then(|u| u.get("id")).and_then(Value::as_u64).map(make_user_id);
    let description = json.get("description").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let artwork = json.get("artwork_url").and_then(Value::as_str);
    let avatar = user.and_then(|u| u.get("avatar_url")).and_then(Value::as_str);

    // SoundCloud playlists include full metadata for the first ~5 tracks and only `{id}` stubs
    // for the rest. Hydrate the stubs in batches of 50.
    let raw_tracks = json.get("tracks").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut stub_ids = Vec::new();
    let mut order = Vec::with_capacity(raw_tracks.len());
    let mut resolved = std::collections::HashMap::new();
    for item in &raw_tracks {
        let Some(tid) = item.get("id").and_then(Value::as_u64) else { continue };
        order.push(tid);
        if let Some(track) = parse_track(item) {
            resolved.insert(tid, track);
        } else {
            stub_ids.push(tid);
        }
    }
    for chunk in stub_ids.chunks(50) {
        let ids_str: String = chunk.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
        if let Ok(Value::Array(items)) = api_get_json(http, &format!("{API_BASE}/tracks?ids={ids_str}")).await {
            for item in &items {
                if let Some(track) = parse_track(item)
                    && let Some(tid) = track_id(&track.id)
                {
                    resolved.insert(tid, track);
                }
            }
        }
    }
    let tracks: Vec<Track> = order.into_iter().filter_map(|tid| resolved.remove(&tid)).collect();
    let thumbs = {
        let t = artwork_thumbs(artwork, avatar);
        if !t.is_empty() { t } else { tracks.first().map(|tr| tr.thumbs.clone()).unwrap_or_default() }
    };
    let artists = if !author.is_empty() { vec![Link { name: author.clone(), id: author_id }] } else { Vec::new() };
    let count = Some(tracks.len() as u64);

    Ok(Collection {
        id: make_playlist_id(id),
        is_album: json.get("is_album").and_then(Value::as_bool).unwrap_or(false),
        save_id: None,
        mix: None,
        title,
        subtitle: if author.is_empty() { "SoundCloud".to_owned() } else { format!("{author} • SoundCloud") },
        artists,
        description,
        thumbs,
        tracks,
        album_credit_videos: Vec::new(),
        set_ids: Vec::new(),
        count,
        owned: false,
        sorts: Vec::new(),
        suggestions_token: None,
    })
}

pub async fn artist(http: &reqwest::Client, id: u64) -> Result<ArtistPage> {
    let user_url = format!("{API_BASE}/users/{id}");
    let tracks_url = format!("{API_BASE}/users/{id}/tracks?limit=50");
    let playlists_url = format!("{API_BASE}/users/{id}/playlists?limit=20");
    let (user_res, tracks_res, playlists_res) = tokio::join!(
        api_get_json(http, &user_url),
        api_get_json(http, &tracks_url),
        api_get_json(http, &playlists_url),
    );
    let user = user_res?;
    let name = user.get("username").and_then(Value::as_str).unwrap_or("SoundCloud").trim().to_owned();
    let followers = user.get("followers_count").and_then(Value::as_u64);
    let description = user.get("description").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let avatar = user.get("avatar_url").and_then(Value::as_str);

    let top: Vec<Track> = tracks_res
        .ok()
        .and_then(|v| v.get("collection").and_then(Value::as_array).cloned())
        .map(|arr| arr.iter().filter_map(parse_track).collect())
        .unwrap_or_default();

    let playlists: Vec<Card> = playlists_res
        .ok()
        .and_then(|v| v.get("collection").and_then(Value::as_array).cloned())
        .map(|arr| arr.iter().filter_map(parse_playlist_card).collect())
        .unwrap_or_default();

    Ok(ArtistPage {
        id: make_user_id(id),
        name,
        banner: artwork_thumbs(avatar, None),
        subscribers: followers,
        monthly_audience: None,
        subscribed: false,
        channel_id: None,
        mix: None,
        asked: std::time::Instant::now(),
        description,
        top,
        top_playlist: None,
        releases: Vec::new(),
        videos: Vec::new(),
        library: Vec::new(),
        library_list: None,
        playlists,
        similar: Vec::new(),
    })
}

pub async fn related(http: &reqwest::Client, id: u64) -> Result<Vec<Track>> {
    let json = api_get_json(http, &format!("{API_BASE}/tracks/{id}/related?limit=20")).await?;
    Ok(json
        .get("collection")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_track).collect())
        .unwrap_or_default())
}

// ------------------------------------------------------------------ URL resolution

pub async fn resolve_url(http: &reqwest::Client, url: &str) -> Result<Option<LinkTo>> {
    // Follow short links (`on.soundcloud.com`, `snd.sc`) so `/resolve` sees the canonical URL.
    let canonical = if url.contains("on.soundcloud.com/") || url.contains("snd.sc/") {
        let resp = http.get(url).header("User-Agent", UA).timeout(REQUEST_TIMEOUT).send().await.map_err(reqwest::Error::without_url)?;
        resp.url().as_str().to_owned()
    } else {
        url.to_owned()
    };
    let encoded: String = url::form_urlencoded::byte_serialize(canonical.as_bytes()).collect();
    let json = api_get_json(http, &format!("{API_BASE}/resolve?url={encoded}")).await?;
    let kind = json.get("kind").and_then(Value::as_str).unwrap_or_default();
    Ok(match kind {
        "track" => parse_track(&json).map(LinkTo::Song),
        "playlist" => json.get("id").and_then(Value::as_u64).map(|id| LinkTo::Page(Target::Playlist(make_playlist_id(id)))),
        "user" => json.get("id").and_then(Value::as_u64).map(|id| LinkTo::Page(Target::Artist(make_user_id(id)))),
        _ => None,
    })
}

// ------------------------------------------------------------------ Stream resolution

#[derive(Clone, Debug, PartialEq, Eq)]
enum TranscodingKind {
    ProgressiveMp3,
    HlsFmp4Aac,
    HlsMp3,
}

#[derive(Clone, Debug)]
struct ChosenTranscoding {
    url: String,
    kind: TranscodingKind,
    kbps: Option<u32>,
}

fn pick_transcoding(transcodings: &[Value]) -> Option<ChosenTranscoding> {
    let mut best: Option<(u8, ChosenTranscoding)> = None;
    for tc in transcodings {
        let Some(url) = tc.get("url").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
        let protocol = tc.pointer("/format/protocol").and_then(Value::as_str).unwrap_or_default();
        let mime = tc.pointer("/format/mime_type").and_then(Value::as_str).unwrap_or_default();
        let preset = tc.get("preset").and_then(Value::as_str).unwrap_or_default();
        let snipped = tc.get("snipped").and_then(Value::as_bool).unwrap_or(false);

        let (base_rank, kind, kbps) = match (protocol, mime) {
            ("hls", m) if m.starts_with("audio/mp4") => {
                // Prefer AAC 256 kbps (Go+) > 160 kbps > 128 kbps > 96 kbps.
                let (rank, kbps) = if preset.contains("256") {
                    (120u8, Some(256))
                } else if preset.contains("160") {
                    (110, Some(160))
                } else if preset.contains("96") {
                    (90, Some(96))
                } else {
                    (95, Some(128))
                };
                (rank, TranscodingKind::HlsFmp4Aac, kbps)
            }
            ("progressive", m) if m.starts_with("audio/mpeg") => (100u8, TranscodingKind::ProgressiveMp3, Some(128)),
            ("hls", m) if m.starts_with("audio/mpeg") => (80, TranscodingKind::HlsMp3, Some(128)),
            _ => continue,
        };
        // Always prefer full tracks over 30-second Go+ previews.
        let rank = if snipped { base_rank.saturating_sub(50) } else { base_rank };
        if best.as_ref().is_none_or(|(b, _)| rank > *b) {
            best = Some((rank, ChosenTranscoding { url: url.to_owned(), kind, kbps }));
        }
    }
    best.map(|(_, c)| c)
}

pub enum SoundCloudStream {
    Progressive {
        url: String,
        size: u64,
        duration_ms: u64,
        kbps: Option<u32>,
    },
    Hls {
        segments: Vec<(f64, String)>,
        init: Option<Bytes>,
        codec: Codec,
        duration_ms: u64,
        kbps: Option<u32>,
    },
}

pub async fn resolve_stream(http: &reqwest::Client, id: u64) -> Result<SoundCloudStream> {
    let track = api_get_json(http, &format!("{API_BASE}/tracks/{id}")).await?;
    let transcodings = track
        .pointer("/media/transcodings")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("SoundCloud track has no playable streams"))?;
    let chosen = pick_transcoding(transcodings).ok_or_else(|| anyhow::anyhow!("SoundCloud track has no supported audio format"))?;
    let duration_ms = track.get("duration").and_then(Value::as_u64).unwrap_or(0);
    let auth = track.get("track_authorization").and_then(Value::as_str);

    let tc_url = match auth {
        Some(auth) if !auth.is_empty() => {
            let sep = if chosen.url.contains('?') { '&' } else { '?' };
            format!("{}{sep}track_authorization={auth}", chosen.url)
        }
        _ => chosen.url.clone(),
    };
    let resolved = api_get_json(http, &tc_url).await?;
    let media_url = resolved
        .get("url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("SoundCloud did not return a stream URL"))?
        .to_owned();

    match chosen.kind {
        TranscodingKind::ProgressiveMp3 => {
            let (final_url, size) = crate::stream::probe_feed(http, &media_url, UA).await?;
            Ok(SoundCloudStream::Progressive {
                url: final_url,
                size,
                duration_ms,
                kbps: chosen.kbps,
            })
        }
        TranscodingKind::HlsFmp4Aac | TranscodingKind::HlsMp3 => {
            let resp = http
                .get(&media_url)
                .header("User-Agent", UA)
                .timeout(STREAM_TIMEOUT)
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
                .map_err(reqwest::Error::without_url)?;
            let base = resp.url().clone();
            let text = resp.text().await.map_err(reqwest::Error::without_url)?;
            let (init_url, playlist) = crate::hls::fmp4_playlist(&base, &text)?;
            let init = match init_url {
                Some(url) => {
                    let bytes = http
                        .get(&url)
                        .header("User-Agent", UA)
                        .timeout(STREAM_TIMEOUT)
                        .send()
                        .await
                        .and_then(reqwest::Response::error_for_status)
                        .map_err(reqwest::Error::without_url)?
                        .bytes()
                        .await
                        .map_err(reqwest::Error::without_url)?;
                    Some(bytes)
                }
                None => None,
            };
            let codec = if chosen.kind == TranscodingKind::HlsFmp4Aac || init.is_some() { Codec::Aac } else { Codec::Mp3 };
            let playlist_ms = (playlist.duration * 1000.0).round() as u64;
            let duration_ms = if playlist_ms > 0 { playlist_ms } else { duration_ms };
            Ok(SoundCloudStream::Hls {
                segments: playlist.segments,
                init,
                codec,
                duration_ms,
                kbps: chosen.kbps,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn id_helpers_round_trip() {
        assert_eq!(make_track_id(2398021050), "soundcloud_2398021050");
        assert!(is_track("soundcloud_2398021050"));
        assert_eq!(track_id("soundcloud_2398021050"), Some(2398021050));
        assert!(!is_track("dQw4w9WgXcQ"));

        assert_eq!(make_playlist_id(352480527), "sc_playlist_352480527");
        assert_eq!(playlist_id("sc_playlist_352480527"), Some(352480527));

        assert_eq!(make_user_id(12345), "sc_user_12345");
        assert_eq!(user_id("sc_user_12345"), Some(12345));
    }

    #[test]
    fn extracts_scripts_and_client_id() {
        let html = r#"<script src="https://a-v2.sndcdn.com/assets/0-abc.js"></script><script src="https://a-v2.sndcdn.com/assets/55-def.js"></script>"#;
        assert_eq!(
            extract_script_urls(html),
            vec!["https://a-v2.sndcdn.com/assets/0-abc.js", "https://a-v2.sndcdn.com/assets/55-def.js"]
        );
        let js = r#"foo=1,client_id:"wWpjnJprPZHR7iMxKjkXiVEcOEGPrC6t",bar=2"#;
        assert_eq!(extract_client_id_from_js(js).as_deref(), Some("wWpjnJprPZHR7iMxKjkXiVEcOEGPrC6t"));
    }

    #[test]
    fn prefers_non_snipped_and_higher_bitrate_transcodings() {
        let list = vec![
            json!({ "url": "https://sc/abr", "preset": "abr_sq", "snipped": false, "format": { "protocol": "hls", "mime_type": "audio/mpegurl" } }),
            json!({ "url": "https://sc/aac96", "preset": "aac_96k", "snipped": false, "format": { "protocol": "hls", "mime_type": "audio/mp4; codecs=\"mp4a.40.2\"" } }),
            json!({ "url": "https://sc/aac160", "preset": "aac_160k", "snipped": false, "format": { "protocol": "hls", "mime_type": "audio/mp4; codecs=\"mp4a.40.2\"" } }),
        ];
        let picked = pick_transcoding(&list).unwrap();
        assert_eq!(picked.url, "https://sc/aac160");
        assert_eq!(picked.kind, TranscodingKind::HlsFmp4Aac);
        assert_eq!(picked.kbps, Some(160));

        // AAC 160k beats 128k progressive MP3; 128k progressive MP3 beats AAC 96k.
        let with_prog = vec![
            json!({ "url": "https://sc/aac160", "preset": "aac_160k", "snipped": false, "format": { "protocol": "hls", "mime_type": "audio/mp4" } }),
            json!({ "url": "https://sc/mp3", "preset": "mp3_1_0", "snipped": false, "format": { "protocol": "progressive", "mime_type": "audio/mpeg" } }),
        ];
        let picked = pick_transcoding(&with_prog).unwrap();
        assert_eq!(picked.url, "https://sc/aac160");
        assert_eq!(picked.kind, TranscodingKind::HlsFmp4Aac);

        let prog_vs_96 = vec![
            json!({ "url": "https://sc/aac96", "preset": "aac_96k", "snipped": false, "format": { "protocol": "hls", "mime_type": "audio/mp4" } }),
            json!({ "url": "https://sc/mp3", "preset": "mp3_1_0", "snipped": false, "format": { "protocol": "progressive", "mime_type": "audio/mpeg" } }),
        ];
        let picked = pick_transcoding(&prog_vs_96).unwrap();
        assert_eq!(picked.url, "https://sc/mp3");
        assert_eq!(picked.kind, TranscodingKind::ProgressiveMp3);

        // Non-snipped HLS beats snipped progressive MP3.
        let mixed = vec![
            json!({ "url": "https://sc/mp3", "preset": "mp3_1_0", "snipped": true, "format": { "protocol": "progressive", "mime_type": "audio/mpeg" } }),
            json!({ "url": "https://sc/aac96", "preset": "aac_96k", "snipped": false, "format": { "protocol": "hls", "mime_type": "audio/mp4" } }),
        ];
        let picked = pick_transcoding(&mixed).unwrap();
        assert_eq!(picked.url, "https://sc/aac96");
    }

    #[test]
    fn parses_track_and_upgrades_artwork() {
        let v = json!({
            "id": 2398021050u64,
            "title": "Test Track",
            "duration": 216190u64,
            "playback_count": 42000u64,
            "artwork_url": "https://i1.sndcdn.com/artworks-abc-large.jpg",
            "user": { "id": 99u64, "username": "Artist", "avatar_url": "https://i1.sndcdn.com/avatars-xyz-large.jpg" }
        });
        let t = parse_track(&v).unwrap();
        assert_eq!(t.id, "soundcloud_2398021050");
        assert_eq!(t.title, "Test Track");
        assert_eq!(t.duration, Some(216));
        assert_eq!(t.plays, Some(42000));
        assert_eq!(t.artists[0].name, "Artist");
        assert_eq!(t.artists[0].id.as_deref(), Some("sc_user_99"));
        assert!(t.thumbs.iter().any(|th| th.url.ends_with("-t500x500.jpg")));
    }

    #[tokio::test]
    #[ignore]
    async fn live_search_and_decode_fmp4_hls() {
        use rodio::Source;
        let http = reqwest::Client::new();
        let results = search(&http, "lofi".to_owned()).await.unwrap();
        assert!(!results.tracks.is_empty(), "SoundCloud search returned no tracks");
        let first = &results.tracks[0];
        let id = track_id(&first.id).unwrap();
        let resolved = resolve_stream(&http, id).await.unwrap();
        match resolved {
            SoundCloudStream::Hls { segments, init, codec, duration_ms, .. } => {
                assert!(!segments.is_empty());
                let (starts, urls): (Vec<f64>, Vec<String>) = segments.into_iter().unzip();
                let fmt = match init {
                    Some(b) => crate::hls::HlsFormat::Fmp4(b),
                    None => crate::hls::HlsFormat::Mp3,
                };
                let shared = crate::stream::Shared::segmented_with(starts, duration_ms, None, fmt, false);
                // Fetch the first 2 segments to verify decoding & seeking.
                let head_urls = urls.into_iter().take(2).collect();
                let head_starts = shared.segments.as_ref().unwrap().iter().take(2).copied().collect();
                let head_shared = crate::stream::Shared::segmented_with(head_starts, duration_ms, None, shared.hls_format.clone(), false);
                crate::stream::download(http, crate::stream::Media::Segments(head_urls), UA.to_owned(), head_shared.clone(), None).await;
                assert!(head_shared.error().is_none(), "{:?}", head_shared.error());

                let mut dec = crate::stream::decoder(head_shared.clone(), true).unwrap();
                let (ch, rate) = (dec.channels().get(), dec.sample_rate().get());
                let samples: Vec<f32> = dec.by_ref().take(rate as usize * ch as usize).collect();
                assert!(!samples.is_empty(), "decoded 0 samples ({codec:?})");
                let rms = (samples.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / samples.len() as f64).sqrt();
                println!("decoded {} ({codec:?}): {ch}ch {rate}Hz, 1s rms={rms:.4}", first.title);
                assert!(rms > 0.001, "decoded audio was silent");

                // Seek to 11s (inside segment 1) and decode 0.5s.
                dec.try_seek(Duration::from_secs(11)).unwrap();
                let after_seek: Vec<f32> = dec.take(rate as usize * ch as usize / 2).collect();
                assert!(!after_seek.is_empty(), "no samples after seek");
            }
            SoundCloudStream::Progressive { url, size, duration_ms, .. } => {
                assert!(size > 0);
                println!("progressive MP3: {} ({size} bytes, {duration_ms} ms, {url})", first.title);
            }
        }
    }

    #[test]
    fn parses_oauth_token_from_raw_header_or_cookie() {
        assert_eq!(parse_oauth_token("2-296086-12345-abcdef"), Some("2-296086-12345-abcdef".into()));
        assert_eq!(parse_oauth_token("OAuth 2-296086-12345-abcdef"), Some("2-296086-12345-abcdef".into()));
        assert_eq!(parse_oauth_token("sc_anonymous_id=xyz; oauth_token=2-296086-12345-abcdef; other=1"), Some("2-296086-12345-abcdef".into()));
        assert_eq!(parse_oauth_token("   "), None);
    }

    #[test]
    fn parses_chart_and_mixed_selection_responses() {
        let charts = json!({
            "collection": [
                {
                    "score": 1000,
                    "track": {
                        "id": 12345,
                        "title": "Chart Track",
                        "duration": 180000,
                        "playback_count": 50000,
                        "user": { "id": 99, "username": "DJ Test" }
                    }
                }
            ]
        });
        let tracks = parse_chart_tracks(&charts);
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].id, "soundcloud_12345");
        assert_eq!(tracks[0].title, "Chart Track");

        let mixed = json!({
            "collection": [
                {
                    "title": "Charts",
                    "items": {
                        "collection": [
                            {
                                "id": 555,
                                "title": "Top Mix",
                                "track_count": 20,
                                "user": { "id": 1, "username": "SoundCloud" }
                            }
                        ]
                    }
                }
            ]
        });
        let cards = parse_mixed_selection_playlists(&mixed);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].title, "Top Mix");
        assert_eq!(cards[0].target, Target::Playlist("sc_playlist_555".into()));
    }

    #[tokio::test]
    #[ignore = "live SoundCloud network check"]
    async fn live_discover_all_music_and_vpop() {
        let http = reqwest::Client::new();
        for genre in ["all-music", "v-pop"] {
            let home = discover(&http, genre).await.unwrap();
            println!("discover({genre}): {} trending, {} fresh, {} playlists, {} artists", home.trending.len(), home.fresh.len(), home.playlists.len(), home.artists.len());
            assert!(!home.trending.is_empty(), "{genre} returned no trending tracks");
            assert!(!home.playlists.is_empty(), "{genre} returned no playlists");
        }
    }
}
