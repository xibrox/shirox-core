//! Watch progress and Continue Watching, kept in one JSON file the app names. The rules follow
//! ContinueWatchingManager.swift: one card per show, an episode counts as watched past the
//! threshold, and a watched episode turns the card into "Up Next" for the following one unless a
//! finished show has no more.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const MAX_ITEMS: usize = 50;

#[derive(Debug, PartialEq, thiserror::Error, uniffi::Error)]
pub enum LibraryError {
    #[error("couldn't save watch progress: {detail}")]
    Storage { detail: String },
}

/// Where a show is on one card: an episode in progress, or (with no `episode_href`) the next
/// episode to start.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, uniffi::Record)]
pub struct WatchProgress {
    /// The show, from `library_show_key`.
    pub show_key: String,
    pub media_title: String,
    pub image_url: Option<String>,
    pub anilist_id: Option<i64>,
    pub module_id: Option<String>,
    /// The show's page on the module, to list its episodes again.
    pub detail_href: Option<String>,
    pub episode_number: i32,
    /// The episode's own href; none on an "Up Next" card nobody has started.
    pub episode_href: Option<String>,
    /// The stream played, to pick the same one when resuming.
    pub stream_title: Option<String>,
    pub watched_seconds: f64,
    pub total_seconds: f64,
    pub total_episodes: Option<i32>,
    pub is_airing: Option<bool>,
    /// Unix seconds; set when saved.
    pub updated_at: i64,
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    items: Vec<WatchProgress>,
    /// "show_key#episode" for every finished episode.
    watched: BTreeSet<String>,
}

/// The key progress is stored under: the AniList id when known, else the module's page.
#[uniffi::export]
pub fn library_show_key(
    anilist_id: Option<i64>,
    module_id: Option<String>,
    detail_href: Option<String>,
) -> String {
    match anilist_id {
        Some(id) => format!("anilist:{id}"),
        None => format!(
            "module:{}:{}",
            module_id.unwrap_or_default(),
            detail_href.unwrap_or_default()
        ),
    }
}

fn watched_key(show_key: &str, episode: i32) -> String {
    format!("{show_key}#{episode}")
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// The "Up Next" card after `item`, or none when a finished show has no episode left. Airing shows
/// always keep one: past the last aired episode it is the "caught up" card.
fn next_up(item: &WatchProgress) -> Option<WatchProgress> {
    let next = item.episode_number + 1;
    if item.is_airing != Some(true)
        && item
            .total_episodes
            .is_some_and(|total| total > 0 && next > total)
    {
        return None;
    }
    Some(WatchProgress {
        episode_number: next,
        // `stream_title` stays, so the next episode starts on the same stream.
        episode_href: None,
        watched_seconds: 0.0,
        total_seconds: 0.0,
        ..item.clone()
    })
}

#[derive(uniffi::Object)]
pub struct WatchLibrary {
    path: PathBuf,
    state: Mutex<State>,
}

impl WatchLibrary {
    fn persist(&self, state: &State) -> Result<(), LibraryError> {
        let storage = |e: std::io::Error| LibraryError::Storage {
            detail: e.to_string(),
        };
        let json = serde_json::to_vec(state).map_err(|e| LibraryError::Storage {
            detail: e.to_string(),
        })?;
        // Written beside the file and renamed over it, so a crash mid-write can't lose progress.
        let temp = self.path.with_extension("tmp");
        std::fs::write(&temp, json).map_err(storage)?;
        std::fs::rename(&temp, &self.path).map_err(storage)
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[uniffi::export]
impl WatchLibrary {
    /// Opens the library at `path`. A file that can't be read is set aside as `.bad` rather than
    /// overwritten, and the library starts empty.
    #[uniffi::constructor]
    pub fn new(path: String) -> Self {
        let path = PathBuf::from(path);
        let state = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                let _ = std::fs::rename(&path, path.with_extension("bad"));
                State::default()
            }),
            Err(_) => State::default(),
        };
        WatchLibrary {
            path,
            state: Mutex::new(state),
        }
    }

    /// Records where an episode is. Past `watched_fraction` (0.9 in the Apple app) the episode
    /// counts as watched and the card moves on to the next one.
    pub fn save_progress(
        &self,
        item: WatchProgress,
        watched_fraction: f64,
    ) -> Result<(), LibraryError> {
        let mut state = self.state();
        state.items.retain(|i| i.show_key != item.show_key);
        let item = WatchProgress {
            updated_at: now(),
            ..item
        };
        let finished = item.total_seconds > 0.0
            && item.watched_seconds / item.total_seconds >= watched_fraction;
        let card = if finished {
            state
                .watched
                .insert(watched_key(&item.show_key, item.episode_number));
            next_up(&item)
        } else {
            Some(item)
        };
        if let Some(card) = card {
            state.items.insert(0, card);
            state.items.truncate(MAX_ITEMS);
        }
        self.persist(&state)
    }

    /// Continue Watching, most recent first.
    pub fn continue_watching(&self) -> Vec<WatchProgress> {
        self.state().items.clone()
    }

    /// The saved position of an episode in progress, to resume from.
    pub fn progress(&self, show_key: String, episode_number: i32) -> Option<WatchProgress> {
        self.state()
            .items
            .iter()
            .find(|i| {
                i.show_key == show_key
                    && i.episode_number == episode_number
                    && i.episode_href.is_some()
            })
            .cloned()
    }

    pub fn is_watched(&self, show_key: String, episode_number: i32) -> bool {
        self.state()
            .watched
            .contains(&watched_key(&show_key, episode_number))
    }

    /// Takes a show off Continue Watching. Its watched episodes stay watched.
    pub fn remove(&self, show_key: String) -> Result<(), LibraryError> {
        let mut state = self.state();
        state.items.retain(|i| i.show_key != show_key);
        self.persist(&state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> String {
        let dir =
            std::env::temp_dir().join(format!("shirox-library-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("library.json");
        let _ = std::fs::remove_file(&path);
        path.to_string_lossy().into_owned()
    }

    fn item(key: &str, episode: i32, watched: f64, total: f64) -> WatchProgress {
        WatchProgress {
            show_key: key.into(),
            media_title: "Show".into(),
            image_url: None,
            anilist_id: None,
            module_id: Some("m".into()),
            detail_href: Some("/show".into()),
            episode_number: episode,
            episode_href: Some(format!("/show/{episode}")),
            stream_title: Some("SUB".into()),
            watched_seconds: watched,
            total_seconds: total,
            total_episodes: Some(12),
            is_airing: Some(false),
            updated_at: 0,
        }
    }

    #[test]
    fn in_progress_episode_is_resumable_and_one_card_per_show() {
        let lib = WatchLibrary::new(temp_path("progress"));
        lib.save_progress(item("a", 3, 100.0, 1400.0), 0.9).unwrap();
        lib.save_progress(item("b", 1, 50.0, 1400.0), 0.9).unwrap();
        lib.save_progress(item("a", 3, 600.0, 1400.0), 0.9).unwrap();
        let cards = lib.continue_watching();
        assert_eq!(
            cards
                .iter()
                .map(|c| c.show_key.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"],
            "most recent first, no duplicates"
        );
        assert_eq!(lib.progress("a".into(), 3).unwrap().watched_seconds, 600.0);
        assert!(cards[0].updated_at > 0);
        assert!(!lib.is_watched("a".into(), 3));
    }

    #[test]
    fn finishing_an_episode_moves_to_up_next() {
        let lib = WatchLibrary::new(temp_path("finish"));
        lib.save_progress(item("a", 3, 1300.0, 1400.0), 0.9)
            .unwrap();
        assert!(lib.is_watched("a".into(), 3));
        let card = &lib.continue_watching()[0];
        assert_eq!(
            (
                card.episode_number,
                card.episode_href.as_deref(),
                card.watched_seconds
            ),
            (4, None, 0.0)
        );
        assert_eq!(
            card.stream_title.as_deref(),
            Some("SUB"),
            "the next episode starts on the same stream"
        );
        assert!(
            lib.progress("a".into(), 4).is_none(),
            "nothing to resume on an Up Next card"
        );
    }

    #[test]
    fn last_episode_of_a_finished_show_leaves_no_card_but_airing_shows_keep_one() {
        let lib = WatchLibrary::new(temp_path("last"));
        lib.save_progress(item("done", 12, 1400.0, 1400.0), 0.9)
            .unwrap();
        assert!(lib.continue_watching().is_empty());
        let airing = WatchProgress {
            is_airing: Some(true),
            ..item("airing", 12, 1400.0, 1400.0)
        };
        lib.save_progress(airing, 0.9).unwrap();
        assert_eq!(
            lib.continue_watching()[0].episode_number,
            13,
            "the caught-up card"
        );
    }

    #[test]
    fn survives_reopening_and_sets_a_corrupt_file_aside() {
        let path = temp_path("reopen");
        WatchLibrary::new(path.clone())
            .save_progress(item("a", 2, 10.0, 100.0), 0.9)
            .unwrap();
        assert_eq!(WatchLibrary::new(path.clone()).continue_watching().len(), 1);
        std::fs::write(&path, "{not json").unwrap();
        assert!(
            WatchLibrary::new(path.clone())
                .continue_watching()
                .is_empty()
        );
        assert!(
            PathBuf::from(&path).with_extension("bad").exists(),
            "the unreadable file is kept"
        );
    }

    #[test]
    fn remove_and_keys() {
        let lib = WatchLibrary::new(temp_path("remove"));
        lib.save_progress(item("a", 1, 10.0, 100.0), 0.9).unwrap();
        lib.remove("a".into()).unwrap();
        assert!(lib.continue_watching().is_empty());
        assert_eq!(
            library_show_key(Some(21), Some("m".into()), None),
            "anilist:21"
        );
        assert_eq!(
            library_show_key(None, Some("m".into()), Some("/x".into())),
            "module:m:/x"
        );
    }
}
