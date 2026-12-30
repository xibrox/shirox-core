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
    /// An extra such as 12.5, numbered 12 here: it never counts as that episode.
    #[serde(default)]
    #[uniffi(default = false)]
    pub is_extra: bool,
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
    /// A movie's or show's IMDb id.
    #[serde(default)]
    #[uniffi(default = None)]
    pub title_id: Option<String>,
    /// One thing to watch, with no episode to name.
    #[serde(default)]
    #[uniffi(default = false)]
    pub is_movie: bool,
    /// Where a list has several seasons, whose numbers start again in each.
    #[serde(default)]
    #[uniffi(default = None)]
    pub season: Option<i32>,
    /// On an "Up Next" card: the episode it follows, since the number alone could be another season's.
    #[serde(default)]
    #[uniffi(default = None)]
    pub after_href: Option<String>,
}

/// Where a manga was left; one per manga.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, uniffi::Record)]
pub struct ReadingProgress {
    pub module_id: String,
    pub manga_href: String,
    pub title: String,
    pub image_url: Option<String>,
    pub chapter_href: String,
    pub chapter_name: String,
    /// The page at the top of the screen, from 0, and how far into it (0 to 1): a webtoon's pages
    /// are many screens tall.
    pub page: i32,
    pub page_fraction: f64,
    pub total_pages: i32,
    /// Unix seconds; set when saved.
    pub updated_at: i64,
}

/// Which AniList entry a module's manga is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, uniffi::Record)]
pub struct MangaLink {
    pub module_id: String,
    pub manga_href: String,
    /// None when the user chose not to track it.
    pub anilist_id: Option<i64>,
    pub title: String,
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    items: Vec<WatchProgress>,
    /// "show_key#episode" for every finished episode.
    watched: BTreeSet<String>,
    /// (show_key, episode_href) for the same: numbers repeat when a module lists several seasons.
    #[serde(default)]
    watched_links: BTreeSet<(String, String)>,
    // Files from before manga have neither.
    #[serde(default)]
    reading: Vec<ReadingProgress>,
    /// (module, manga, chapter) for every chapter read to its end.
    #[serde(default)]
    read: BTreeSet<(String, String, String)>,
    #[serde(default)]
    links: Vec<MangaLink>,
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
        is_extra: false,
        // `stream_title` stays, so the next episode starts on the same stream.
        episode_href: None,
        after_href: item.episode_href.clone(),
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
            if !item.is_extra {
                state
                    .watched
                    .insert(watched_key(&item.show_key, item.episode_number));
            }
            if let Some(href) = &item.episode_href {
                state
                    .watched_links
                    .insert((item.show_key.clone(), href.clone()));
            }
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

    /// The episodes of a show watched to their end, by href.
    pub fn watched_links(&self, show_key: String) -> Vec<String> {
        self.state()
            .watched_links
            .iter()
            .filter(|(show, _)| *show == show_key)
            .map(|(_, href)| href.clone())
            .collect()
    }

    /// Takes a show off Continue Watching. Its watched episodes stay watched.
    pub fn remove(&self, show_key: String) -> Result<(), LibraryError> {
        let mut state = self.state();
        state.items.retain(|i| i.show_key != show_key);
        self.persist(&state)
    }

    /// Records where a manga was left, and its chapter as read when `finished`.
    pub fn save_reading(&self, item: ReadingProgress, finished: bool) -> Result<(), LibraryError> {
        let mut state = self.state();
        state
            .reading
            .retain(|i| (&i.module_id, &i.manga_href) != (&item.module_id, &item.manga_href));
        if finished {
            state.read.insert((
                item.module_id.clone(),
                item.manga_href.clone(),
                item.chapter_href.clone(),
            ));
        }
        state.reading.insert(
            0,
            ReadingProgress {
                updated_at: now(),
                ..item
            },
        );
        state.reading.truncate(MAX_ITEMS);
        self.persist(&state)
    }

    /// Continue Reading, most recent first.
    pub fn continue_reading(&self) -> Vec<ReadingProgress> {
        self.state().reading.clone()
    }

    /// The chapters of a manga read to their end, by href.
    pub fn read_chapters(&self, module_id: String, manga_href: String) -> Vec<String> {
        self.state()
            .read
            .iter()
            .filter(|(module, manga, _)| (module, manga) == (&module_id, &manga_href))
            .map(|(_, _, chapter)| chapter.clone())
            .collect()
    }

    pub fn manga_link(&self, module_id: String, manga_href: String) -> Option<MangaLink> {
        self.state()
            .links
            .iter()
            .find(|l| (&l.module_id, &l.manga_href) == (&module_id, &manga_href))
            .cloned()
    }

    /// Where an AniList manga is read: every module's manga linked to it, the newest link first.
    pub fn links_to_manga(&self, anilist_id: i64) -> Vec<MangaLink> {
        self.state()
            .links
            .iter()
            .rev()
            .filter(|l| l.anilist_id == Some(anilist_id))
            .cloned()
            .collect()
    }

    pub fn set_manga_link(&self, link: MangaLink) -> Result<(), LibraryError> {
        let mut state = self.state();
        state
            .links
            .retain(|l| (&l.module_id, &l.manga_href) != (&link.module_id, &link.manga_href));
        state.links.push(link);
        self.persist(&state)
    }

    /// Takes a manga off Continue Reading. Its read chapters stay read.
    pub fn remove_reading(
        &self,
        module_id: String,
        manga_href: String,
    ) -> Result<(), LibraryError> {
        let mut state = self.state();
        state
            .reading
            .retain(|i| (&i.module_id, &i.manga_href) != (&module_id, &manga_href));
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
            is_extra: false,
            episode_href: Some(format!("/show/{episode}")),
            stream_title: Some("SUB".into()),
            watched_seconds: watched,
            total_seconds: total,
            total_episodes: Some(12),
            is_airing: Some(false),
            updated_at: 0,
            title_id: None,
            is_movie: false,
            season: None,
            after_href: None,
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
        assert_eq!(card.after_href.as_deref(), Some("/show/3"));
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
    fn an_extra_is_watched_by_its_link_only() {
        let lib = WatchLibrary::new(temp_path("extra"));
        let extra = WatchProgress {
            is_extra: true,
            episode_href: Some("/show/11.5".into()),
            ..item("a", 11, 1400.0, 1400.0)
        };
        lib.save_progress(extra, 0.9).unwrap();
        assert!(!lib.is_watched("a".into(), 11));
        assert_eq!(lib.watched_links("a".into()), ["/show/11.5"]);
        let card = &lib.continue_watching()[0];
        assert_eq!((card.episode_number, card.is_extra), (12, false));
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
    fn reading_keeps_one_place_per_manga_beside_older_progress() {
        let path = temp_path("reading");
        // As saved before manga existed.
        std::fs::write(&path, r#"{"items":[],"watched":["anilist:1#1"]}"#).unwrap();
        let place = |manga: &str, chapter: &str, page| ReadingProgress {
            module_id: "m".into(),
            manga_href: manga.into(),
            title: "T".into(),
            image_url: None,
            chapter_href: chapter.into(),
            chapter_name: "C".into(),
            page,
            page_fraction: 0.5,
            total_pages: 9,
            updated_at: 0,
        };
        let lib = WatchLibrary::new(path.clone());
        lib.save_reading(place("a", "1", 8), true).unwrap();
        lib.save_reading(place("b", "1", 2), false).unwrap();
        lib.save_reading(place("a", "2", 1), false).unwrap();
        let lib = WatchLibrary::new(path);
        assert!(lib.is_watched("anilist:1".into(), 1), "kept");
        let cards = lib.continue_reading();
        assert_eq!(cards.len(), 2);
        assert_eq!((cards[0].chapter_href.as_str(), cards[0].page), ("2", 1));
        assert_eq!(lib.read_chapters("m".into(), "a".into()), ["1"]);
        assert!(lib.read_chapters("m".into(), "b".into()).is_empty());
        let link = |id| MangaLink {
            module_id: "m".into(),
            manga_href: "a".into(),
            anilist_id: id,
            title: "T".into(),
        };
        lib.set_manga_link(link(Some(7))).unwrap();
        lib.set_manga_link(MangaLink {
            module_id: "n".into(),
            ..link(Some(7))
        })
        .unwrap();
        let modules = |id| -> Vec<String> {
            let links = lib.links_to_manga(id);
            links.into_iter().map(|l| l.module_id).collect()
        };
        assert_eq!(modules(7), ["n", "m"]);
        lib.set_manga_link(link(None)).unwrap();
        assert_eq!(modules(7), ["n"]);
        assert_eq!(lib.manga_link("m".into(), "a".into()), Some(link(None)));
        assert_eq!(lib.manga_link("m".into(), "b".into()), None);
        lib.remove_reading("m".into(), "a".into()).unwrap();
        assert_eq!(lib.continue_reading().len(), 1);
        assert_eq!(lib.read_chapters("m".into(), "a".into()), ["1"]);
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
