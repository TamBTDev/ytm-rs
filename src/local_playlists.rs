//! Local playlists stored on disk (`local-playlists.json`).
//!
//! Unlike YouTube Music's server-side playlists (which only accept YouTube video IDs),
//! local playlists can hold tracks from any source — SoundCloud, YouTube Music, and TikTok —
//! and work whether or not the user is signed in to Google.

use std::collections::HashSet;
use std::path::Path;

use crate::backend::Collection;
use crate::model::{Card, Target, Thumb, Track};

const FILE: &str = "local-playlists.json";
const COVERS_DIR: &str = "local-covers";
const PREFIX: &str = "local_pl_";

pub fn is_local(id: &str) -> bool {
    id.starts_with(PREFIX) && id.len() > PREFIX.len()
}

/// Path on disk for a local playlist's custom cover JPEG, if `id` is a valid local playlist ID.
pub fn cover_path(dir: &Path, id: &str) -> Option<std::path::PathBuf> {
    let valid = is_local(id) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    valid.then(|| dir.join(COVERS_DIR).join(format!("{id}.jpg")))
}

/// Read the saved custom cover JPEG bytes for a local playlist, if present.
pub fn load_cover(dir: &Path, id: &str) -> Option<Vec<u8>> {
    let path = cover_path(dir, id)?;
    std::fs::read(path).ok()
}

fn save_cover(dir: &Path, id: &str, jpeg: &[u8]) -> bool {
    let Some(path) = cover_path(dir, id) else { return false };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("jpg.tmp");
    match std::fs::write(&tmp, jpeg).and_then(|()| std::fs::rename(&tmp, &path)) {
        Ok(()) => true,
        Err(e) => {
            log::warn!("local_playlists: couldn't save cover for {id}: {e}");
            false
        }
    }
}

fn remove_cover(dir: &Path, id: &str) {
    if let Some(path) = cover_path(dir, id) {
        let _ = std::fs::remove_file(path);
    }
}

fn new_id() -> String {
    format!("{PREFIX}{}", uuid::Uuid::new_v4().simple())
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LocalPlaylist {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    /// Non-zero when a custom cover JPEG is stored in `local-covers/<id>.jpg`;
    /// incremented on each change to bust the UI image cache.
    #[serde(default)]
    pub cover_rev: u32,
    pub tracks: Vec<Track>,
}

impl LocalPlaylist {
    fn thumbs(&self) -> Vec<Thumb> {
        if self.cover_rev > 0 {
            vec![Thumb { url: format!("{}{}?v={}", crate::images::LOCAL_COVER, self.id, self.cover_rev), width: 600, height: 600 }]
        } else {
            self.tracks.first().map(|t| t.thumbs.clone()).unwrap_or_default()
        }
    }

    pub fn card(&self) -> Card {
        let count = self.tracks.len() as u64;
        let subtitle = format!("{} • {}", crate::tr!("ui-local-playlist"), crate::tr!("status-songs", count = count));
        let thumbs = self.thumbs();
        Card {
            title: self.title.clone(),
            subtitle,
            thumbs,
            target: Target::Playlist(self.id.clone()),
            round: false,
            links: Vec::new(),
            album: None,
        }
    }

    pub fn collection(&self) -> Collection {
        let thumbs = self.thumbs();
        let set_ids = self.tracks.iter().enumerate().map(|(i, t)| Some(format!("{i}:{}", t.id))).collect();
        Collection {
            id: self.id.clone(),
            is_album: false,
            save_id: None,
            mix: None,
            title: self.title.clone(),
            subtitle: crate::tr!("ui-local-playlist").to_owned(),
            artists: Vec::new(),
            description: (!self.description.trim().is_empty()).then(|| self.description.clone()),
            thumbs,
            tracks: self.tracks.clone(),
            album_credit_videos: Vec::new(),
            set_ids,
            count: Some(self.tracks.len() as u64),
            owned: true,
            sorts: Vec::new(),
            suggestions_token: None,
        }
    }
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct LocalPlaylists {
    pub lists: Vec<LocalPlaylist>,
}

impl LocalPlaylists {
    pub fn load(dir: &Path) -> Self {
        std::fs::read(dir.join(FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) {
        let path = dir.join(FILE);
        let tmp = path.with_extension("json.tmp");
        let res = serde_json::to_vec_pretty(self)
            .map_err(std::io::Error::other)
            .and_then(|bytes| std::fs::write(&tmp, bytes))
            .and_then(|()| std::fs::rename(&tmp, &path));
        if let Err(e) = res {
            log::warn!("local_playlists: couldn't save: {e}");
        }
    }

    pub fn get(&self, id: &str) -> Option<&LocalPlaylist> {
        self.lists.iter().find(|p| p.id == id)
    }

    pub fn cards(&self) -> Vec<Card> {
        self.lists.iter().map(LocalPlaylist::card).collect()
    }

    pub fn collection(&self, id: &str) -> Option<Collection> {
        self.get(id).map(LocalPlaylist::collection)
    }

    pub fn playlists_with(&self, track_id: &str) -> HashSet<String> {
        self.lists
            .iter()
            .filter(|p| p.tracks.iter().any(|t| t.id == track_id))
            .map(|p| p.id.clone())
            .collect()
    }

    pub fn create(&mut self, dir: &Path, title: String, tracks: Vec<Track>) -> LocalPlaylist {
        let mut seen = HashSet::new();
        let deduped: Vec<Track> = tracks.into_iter().filter(|t| seen.insert(t.id.clone())).collect();
        let pl = LocalPlaylist {
            id: new_id(),
            title: title.trim().to_owned(),
            description: String::new(),
            cover_rev: 0,
            tracks: deduped,
        };
        self.lists.insert(0, pl.clone());
        self.save(dir);
        pl
    }

    pub fn edit(&mut self, dir: &Path, id: &str, title: String, description: String, cover: Option<Option<&[u8]>>) -> bool {
        let Some(pl) = self.lists.iter_mut().find(|p| p.id == id) else { return false };
        pl.title = title.trim().to_owned();
        pl.description = description.trim().to_owned();
        match cover {
            Some(Some(jpeg)) => {
                if save_cover(dir, id, jpeg) {
                    pl.cover_rev = pl.cover_rev.saturating_add(1).max(1);
                }
            }
            Some(None) => {
                remove_cover(dir, id);
                pl.cover_rev = 0;
            }
            None => {}
        }
        self.save(dir);
        true
    }

    pub fn delete(&mut self, dir: &Path, id: &str) -> bool {
        let before = self.lists.len();
        self.lists.retain(|p| p.id != id);
        if self.lists.len() != before {
            remove_cover(dir, id);
            self.save(dir);
            true
        } else {
            false
        }
    }

    /// Adds `tracks` to local playlist `id`, skipping tracks already present.
    /// Returns how many new tracks were added.
    pub fn add_tracks(&mut self, dir: &Path, id: &str, tracks: &[Track]) -> usize {
        let Some(pl) = self.lists.iter_mut().find(|p| p.id == id) else { return 0 };
        let mut existing: HashSet<String> = pl.tracks.iter().map(|t| t.id.clone()).collect();
        let mut added = 0;
        for t in tracks {
            if existing.insert(t.id.clone()) {
                pl.tracks.push(t.clone());
                added += 1;
            }
        }
        if added > 0 {
            self.save(dir);
        }
        added
    }

    pub fn remove_track(&mut self, dir: &Path, id: &str, track_id: &str) -> bool {
        let Some(pl) = self.lists.iter_mut().find(|p| p.id == id) else { return false };
        let before = pl.tracks.len();
        pl.tracks.retain(|t| t.id != track_id);
        if pl.tracks.len() != before {
            self.save(dir);
            true
        } else {
            false
        }
    }

    pub fn remove_rows(&mut self, dir: &Path, id: &str, rows: &[usize]) -> bool {
        let Some(pl) = self.lists.iter_mut().find(|p| p.id == id) else { return false };
        let mut indices: Vec<usize> = rows.iter().copied().filter(|&i| i < pl.tracks.len()).collect();
        indices.sort_unstable();
        indices.dedup();
        if indices.is_empty() {
            return false;
        }
        for i in indices.into_iter().rev() {
            pl.tracks.remove(i);
        }
        self.save(dir);
        true
    }

    pub fn move_row(&mut self, dir: &Path, id: &str, from: usize, gap: usize) -> bool {
        let Some(pl) = self.lists.iter_mut().find(|p| p.id == id) else { return false };
        let n = pl.tracks.len();
        if from >= n || gap > n {
            return false;
        }
        let to = if gap > from { gap - 1 } else { gap };
        if to == from {
            return false;
        }
        let t = pl.tracks.remove(from);
        pl.tracks.insert(to, t);
        self.save(dir);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Link;

    fn track(id: &str, title: &str) -> Track {
        Track {
            id: id.to_owned(),
            title: title.to_owned(),
            artists: vec![Link { name: "Artist".to_owned(), id: None }],
            ..Default::default()
        }
    }

    #[test]
    fn crud_and_persistence_round_trip() {
        let dir = std::env::temp_dir().join(format!("ytm-rs-local-pl-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();

        let mut store = LocalPlaylists::load(&dir);
        assert!(store.lists.is_empty());

        let pl = store.create(&dir, "Mixed Vibes".into(), vec![track("soundcloud_1", "SC Song"), track("dQw4w9WgXcQ", "YT Song")]);
        assert!(is_local(&pl.id));
        assert_eq!(store.add_tracks(&dir, &pl.id, &[track("soundcloud_1", "Dup"), track("tiktok_99", "TT Clip")]), 1);
        assert!(store.playlists_with("tiktok_99").contains(&pl.id));
        assert!(store.move_row(&dir, &pl.id, 2, 0));

        let reloaded = LocalPlaylists::load(&dir);
        let got = reloaded.get(&pl.id).unwrap();
        assert_eq!(got.tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["tiktok_99", "soundcloud_1", "dQw4w9WgXcQ"]);

        let mut store = reloaded;
        assert!(store.edit(&dir, &pl.id, "Renamed".into(), "Desc".into(), None));
        assert!(store.remove_rows(&dir, &pl.id, &[1]));
        assert_eq!(store.get(&pl.id).unwrap().tracks.len(), 2);
        assert!(store.delete(&dir, &pl.id));
        assert!(LocalPlaylists::load(&dir).lists.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
