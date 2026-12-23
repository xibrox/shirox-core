//! Signing in to AniList and moving its list along as episodes are watched. Ported from
//! AniListAuthManager.swift and ContinueWatchingManager.remoteTrackDecision.

use std::collections::HashSet;

use serde::Deserialize;
use serde_json::json;

use crate::anilist::{AniListClient, AniListError, Media, RawMedia, checked, decode};

/// The app's AniList client (the same as the Apple app's); the token comes back to shirox://auth.
pub const ANILIST_CLIENT_ID: &str = "38624";

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct Viewer {
    pub id: i64,
    pub name: String,
    pub avatar: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ListStatus {
    Current,
    Planning,
    Completed,
    Dropped,
    Paused,
    Repeating,
}

impl ListStatus {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "CURRENT" => Self::Current,
            "PLANNING" => Self::Planning,
            "COMPLETED" => Self::Completed,
            "DROPPED" => Self::Dropped,
            "PAUSED" => Self::Paused,
            "REPEATING" => Self::Repeating,
            _ => return None,
        })
    }

    fn api(self) -> &'static str {
        match self {
            Self::Current => "CURRENT",
            Self::Planning => "PLANNING",
            Self::Completed => "COMPLETED",
            Self::Dropped => "DROPPED",
            Self::Paused => "PAUSED",
            Self::Repeating => "REPEATING",
        }
    }
}

/// What watching an episode did to the AniList entry.
#[derive(Debug, Clone, PartialEq, uniffi::Enum)]
pub enum TrackResult {
    /// Already at or past that episode, and progress is never lowered.
    Skipped,
    Saved {
        status: ListStatus,
        progress: i32,
    },
}

/// Where a show is on the user's list; no status means it isn't on it.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ListState {
    pub status: Option<ListStatus>,
    pub progress: i32,
    pub repeat: i32,
    /// How many chapters a manga has, once AniList knows.
    pub chapters: Option<i32>,
}

/// One show on the user's list.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ListEntry {
    pub media: Media,
    pub status: ListStatus,
    pub progress: i32,
}

#[derive(Debug, PartialEq)]
enum Decision {
    Skip,
    Write {
        status: ListStatus,
        progress: i32,
        increment_repeat: bool,
    },
}

/// The same rules as the Apple app: a finished show starts a rewatch, unless it's only the last
/// episode seen again; the last episode completes it, and with `never_reduce` an episode at or below the tracked one changes nothing.
fn decide(
    current: Option<ListStatus>,
    current_progress: i32,
    episode: i32,
    total_episodes: Option<i32>,
    is_completed: bool,
    never_reduce: bool,
) -> Decision {
    let write = |status, increment_repeat| Decision::Write {
        status,
        progress: episode,
        increment_repeat,
    };
    match current {
        Some(ListStatus::Completed) if total_episodes == Some(1) => {
            write(ListStatus::Completed, true)
        }
        Some(ListStatus::Completed) if is_completed => Decision::Skip,
        Some(ListStatus::Completed) => write(ListStatus::Repeating, true),
        Some(ListStatus::Repeating) if is_completed => write(ListStatus::Completed, false),
        _ if never_reduce && episode <= current_progress => Decision::Skip,
        Some(ListStatus::Repeating) => write(ListStatus::Repeating, false),
        _ => write(
            if is_completed {
                ListStatus::Completed
            } else {
                ListStatus::Current
            },
            false,
        ),
    }
}

/// What reading a chapter does. Progress only ever goes up, and reading again stays reading again.
/// The last chapter completes a manga whose length AniList knows, which it does once it's finished.
fn decide_manga(
    current: Option<ListStatus>,
    current_progress: i32,
    chapter: i32,
    total: Option<i32>,
) -> Decision {
    let total = total.filter(|t| *t > 0);
    let progress = total.map_or(chapter, |t| chapter.min(t));
    if current.is_some() && progress <= current_progress {
        return Decision::Skip;
    }
    let status = match current {
        _ if total == Some(progress) => ListStatus::Completed,
        Some(ListStatus::Repeating) => ListStatus::Repeating,
        _ => ListStatus::Current,
    };
    Decision::Write {
        status,
        progress,
        increment_repeat: false,
    }
}

/// The result that is the manga a module calls `title`: one of the first three with that very title,
/// compared by letters and digits, since sites and AniList write apostrophes and dashes differently.
/// None rather than a guess, which would change the wrong entry on the user's list.
#[uniffi::export]
pub fn anilist_same_title(title: String, results: Vec<Media>) -> Option<Media> {
    let plain = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    let wanted = plain(&title);
    results.into_iter().take(3).find(|m| {
        !wanted.is_empty()
            && [&m.title.english, &m.title.romaji, &m.title.native]
                .into_iter()
                .flatten()
                .any(|t| plain(t) == wanted)
    })
}

#[derive(Deserialize)]
#[allow(non_snake_case)]
struct RawViewerData {
    Viewer: Option<RawViewer>,
}

#[derive(Deserialize)]
struct RawViewer {
    id: i64,
    name: String,
    avatar: Option<RawAvatar>,
}

#[derive(Deserialize)]
struct RawAvatar {
    large: Option<String>,
}

#[derive(Deserialize)]
#[allow(non_snake_case)]
struct RawEntryData {
    Media: Option<RawEntryMedia>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEntryMedia {
    chapters: Option<i32>,
    media_list_entry: Option<RawEntry>,
}

#[derive(Deserialize)]
struct RawEntry {
    status: Option<String>,
    progress: Option<i32>,
    repeat: Option<i32>,
}

#[derive(Deserialize)]
#[allow(non_snake_case)]
struct RawListData {
    MediaListCollection: Option<RawCollection>,
}

#[derive(Deserialize)]
struct RawCollection {
    lists: Vec<RawList>,
}

#[derive(Deserialize)]
struct RawList {
    entries: Vec<RawListEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawListEntry {
    status: Option<String>,
    progress: Option<i32>,
    updated_at: Option<i64>,
    media: RawMedia,
}

/// A status this doesn't know is an error, so it can't pass for a show that isn't on the list.
fn parse_state(body: &str) -> Result<ListState, AniListError> {
    let media = checked(decode::<RawEntryData>(body)?)?
        .Media
        .ok_or(AniListError::NoData)?;
    let chapters = media.chapters;
    let Some(entry) = media.media_list_entry else {
        return Ok(ListState {
            status: None,
            progress: 0,
            repeat: 0,
            chapters,
        });
    };
    let status = entry
        .status
        .as_deref()
        .and_then(ListStatus::parse)
        .ok_or_else(|| AniListError::Decode {
            detail: format!("list status {:?}", entry.status),
        })?;
    Ok(ListState {
        status: Some(status),
        progress: entry.progress.unwrap_or(0),
        repeat: entry.repeat.unwrap_or(0),
        chapters,
    })
}

/// Every show once, most recently changed first. AniList repeats a show in each custom list it is
/// on, and one hidden from the status lists is only in those.
fn parse_list(body: &str) -> Result<Vec<ListEntry>, AniListError> {
    let mut raw: Vec<RawListEntry> = checked(decode::<RawListData>(body)?)?
        .MediaListCollection
        .ok_or(AniListError::NoData)?
        .lists
        .into_iter()
        .flat_map(|list| list.entries)
        .collect();
    raw.sort_by_key(|e| std::cmp::Reverse(e.updated_at));
    let mut seen = HashSet::new();
    Ok(raw
        .into_iter()
        .filter_map(|e| {
            let status = ListStatus::parse(e.status.as_deref()?)?;
            seen.insert(e.media.id).then(|| ListEntry {
                media: e.media.into(),
                status,
                progress: e.progress.unwrap_or(0),
            })
        })
        .collect())
}

/// The page that signs in to AniList and sends the token to shirox://auth#access_token=….
#[uniffi::export]
pub fn anilist_login_url() -> String {
    format!(
        "https://anilist.co/api/v2/oauth/authorize?client_id={ANILIST_CLIENT_ID}&response_type=token"
    )
}

/// The token in a shirox://auth#access_token=… address, if it carries one.
#[uniffi::export]
pub fn anilist_token_from_callback(url: String) -> Option<String> {
    let (_, fragment) = url.split_once('#')?;
    fragment
        .split('&')
        .find_map(|pair| pair.strip_prefix("access_token="))
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
}

impl AniListClient {
    fn list(&self, token: String, media_type: &str) -> Result<Vec<ListEntry>, AniListError> {
        // By id rather than the name kept at sign-in, which the user can change.
        let user = self.viewer(token.clone())?.id;
        let body = self.post_as(
            Some(&token),
            "query ($user: Int, $type: MediaType) { MediaListCollection(userId: $user, type: $type) { lists { entries {
               status progress updatedAt
               media { id title { romaji english native } coverImage { large extraLarge } episodes chapters status }
             } } } }",
            json!({ "user": user, "type": media_type }),
        )?;
        parse_list(&body)
    }
}

#[uniffi::export]
impl AniListClient {
    /// The user a token signs in as.
    pub fn viewer(&self, token: String) -> Result<Viewer, AniListError> {
        let body = self.post_as(
            Some(&token),
            "query { Viewer { id name avatar { large } } }",
            json!({}),
        )?;
        let viewer = checked(decode::<RawViewerData>(&body)?)?
            .Viewer
            .ok_or(AniListError::NoData)?;
        Ok(Viewer {
            id: viewer.id,
            name: viewer.name,
            avatar: viewer.avatar.and_then(|a| a.large),
        })
    }

    /// The signed-in user's anime list.
    pub fn anime_list(&self, token: String) -> Result<Vec<ListEntry>, AniListError> {
        self.list(token, "ANIME")
    }

    /// The signed-in user's manga list.
    pub fn manga_list(&self, token: String) -> Result<Vec<ListEntry>, AniListError> {
        self.list(token, "MANGA")
    }

    /// Where a show is on the signed-in user's list.
    pub fn list_state(&self, token: String, media_id: i64) -> Result<ListState, AniListError> {
        parse_state(&self.post_as(
            Some(&token),
            "query ($id: Int) { Media(id: $id) { chapters mediaListEntry { status progress repeat } } }",
            json!({ "id": media_id }),
        )?)
    }

    /// Sets a show's status and progress, adding it to the list if needed. Without `repeat` the
    /// rewatch count stays as it is, and so does everything else on the entry.
    pub fn save_entry(
        &self,
        token: String,
        media_id: i64,
        status: ListStatus,
        progress: i32,
        repeat: Option<i32>,
    ) -> Result<(), AniListError> {
        let mut variables =
            json!({ "mediaId": media_id, "status": status.api(), "progress": progress });
        if let Some(repeat) = repeat {
            variables["repeat"] = json!(repeat);
        }
        let body = self.post_as(
            Some(&token),
            "mutation ($mediaId: Int, $status: MediaListStatus, $progress: Int, $repeat: Int) {
               SaveMediaListEntry(mediaId: $mediaId, status: $status, progress: $progress, repeat: $repeat) { id }
             }",
            variables,
        )?;
        checked(decode::<serde_json::Value>(&body)?)?;
        Ok(())
    }

    /// Records a watched episode on the signed-in user's list. An airing show is never completed,
    /// whatever its episode count says, since more episodes are coming.
    pub fn track_episode(
        &self,
        token: String,
        media_id: i64,
        episode: i32,
        total_episodes: Option<i32>,
        is_airing: bool,
        never_reduce: bool,
    ) -> Result<TrackResult, AniListError> {
        let entry = self.list_state(token.clone(), media_id)?;
        let is_completed = !is_airing && total_episodes == Some(episode);
        match decide(
            entry.status,
            entry.progress,
            episode,
            total_episodes,
            is_completed,
            never_reduce,
        ) {
            Decision::Skip => Ok(TrackResult::Skipped),
            Decision::Write {
                status,
                progress,
                increment_repeat,
            } => {
                let repeat = increment_repeat.then_some(entry.repeat + 1);
                self.save_entry(token, media_id, status, progress, repeat)?;
                Ok(TrackResult::Saved { status, progress })
            }
        }
    }

    /// Records a read chapter on the signed-in user's list.
    pub fn track_chapter(
        &self,
        token: String,
        media_id: i64,
        chapter: i32,
    ) -> Result<TrackResult, AniListError> {
        let entry = self.list_state(token.clone(), media_id)?;
        match decide_manga(entry.status, entry.progress, chapter, entry.chapters) {
            Decision::Skip => Ok(TrackResult::Skipped),
            Decision::Write {
                status, progress, ..
            } => {
                self.save_entry(token, media_id, status, progress, None)?;
                Ok(TrackResult::Saved { status, progress })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ListStatus::*;

    fn write(status: ListStatus, progress: i32, increment_repeat: bool) -> Decision {
        Decision::Write {
            status,
            progress,
            increment_repeat,
        }
    }

    #[test]
    fn a_new_show_goes_on_watching() {
        assert_eq!(
            decide(None, 0, 1, Some(12), false, true),
            write(Current, 1, false)
        );
        assert_eq!(
            decide(Some(Planning), 0, 3, Some(12), false, true),
            write(Current, 3, false)
        );
    }

    #[test]
    fn the_last_episode_completes() {
        assert_eq!(
            decide(Some(Current), 11, 12, Some(12), true, true),
            write(Completed, 12, false)
        );
    }

    #[test]
    fn never_reduce_skips_earlier_episodes() {
        assert_eq!(
            decide(Some(Current), 5, 3, Some(12), false, true),
            Decision::Skip
        );
        assert_eq!(
            decide(Some(Current), 5, 5, Some(12), false, true),
            Decision::Skip
        );
        assert_eq!(
            decide(Some(Current), 5, 3, Some(12), false, false),
            write(Current, 3, false)
        );
    }

    #[test]
    fn a_finished_show_starts_a_rewatch() {
        assert_eq!(
            decide(Some(Completed), 12, 1, Some(12), false, true),
            write(Repeating, 1, true)
        );
        // Its last episode seen again is no rewatch, and would leave the show unfinished.
        assert_eq!(
            decide(Some(Completed), 12, 12, Some(12), true, false),
            Decision::Skip
        );
        // A movie stays completed and counts one more viewing.
        assert_eq!(
            decide(Some(Completed), 1, 1, Some(1), true, true),
            write(Completed, 1, true)
        );
    }

    #[test]
    fn a_rewatch_moves_on_and_completes() {
        assert_eq!(
            decide(Some(Repeating), 3, 4, Some(12), false, true),
            write(Repeating, 4, false)
        );
        assert_eq!(
            decide(Some(Repeating), 3, 2, Some(12), false, true),
            Decision::Skip
        );
        assert_eq!(
            decide(Some(Repeating), 11, 12, Some(12), true, true),
            write(Completed, 12, false)
        );
    }

    #[test]
    fn a_chapter_only_moves_manga_forward() {
        assert_eq!(decide_manga(None, 0, 1, None), write(Current, 1, false));
        assert_eq!(
            decide_manga(Some(Paused), 4, 5, None),
            write(Current, 5, false)
        );
        assert_eq!(decide_manga(Some(Current), 5, 5, None), Decision::Skip);
        assert_eq!(
            decide_manga(Some(Completed), 61, 1, Some(61)),
            Decision::Skip,
            "a finished manga opened again"
        );
        assert_eq!(
            decide_manga(Some(Repeating), 5, 6, Some(61)),
            write(Repeating, 6, false)
        );
        assert_eq!(
            decide_manga(Some(Current), 60, 63, Some(61)),
            write(Completed, 61, false),
            "the module counts more chapters"
        );
    }

    #[test]
    fn only_the_same_title_matches() {
        let media = |id: i64, english: &str| -> Media {
            serde_json::from_value::<RawMedia>(
                json!({ "id": id, "title": { "romaji": "R", "english": english, "native": null } }),
            )
            .unwrap()
            .into()
        };
        let results = vec![
            media(1, "Frieren Anthology"),
            media(2, "Frieren: Beyond Journey\u{2019}s End"),
            media(3, "x"),
            media(4, "Late"),
        ];
        let find = |t: &str| anilist_same_title(t.into(), results.clone()).map(|m| m.id);
        assert_eq!(find("Frieren - Beyond Journey's End"), Some(2));
        assert_eq!(find("Frieren"), None);
        assert_eq!(find("Late"), None);
        assert_eq!(find("?!"), None);
    }

    #[test]
    fn the_list_has_each_show_once_newest_first() {
        let entry = |id: i64, status: &str, updated: i64| {
            json!({ "status": status, "progress": 3, "updatedAt": updated,
                "media": { "id": id, "title": { "romaji": "A", "english": null, "native": null }, "episodes": 12 } })
        };
        let body = json!({ "data": { "MediaListCollection": { "lists": [
            { "entries": [entry(1, "CURRENT", 10), entry(2, "PLANNING", 30)] },
            // A custom list: one repeat, and one show hidden from the status lists.
            { "entries": [entry(1, "CURRENT", 10), entry(3, "COMPLETED", 20)] },
        ] } } });
        let list = parse_list(&body.to_string()).unwrap();
        assert_eq!(
            list.iter()
                .map(|e| (e.media.id, e.status))
                .collect::<Vec<_>>(),
            [(2, Planning), (3, Completed), (1, Current)]
        );
        assert_eq!((list[2].progress, list[2].media.episodes), (3, Some(12)));
        assert_eq!(
            parse_list(r#"{"data":{"MediaListCollection":null}}"#),
            Err(AniListError::NoData)
        );
    }

    #[test]
    fn a_show_off_the_list_differs_from_an_unreadable_entry() {
        let state = |entry: serde_json::Value| {
            parse_state(
                &json!({ "data": { "Media": { "chapters": 61, "mediaListEntry": entry } } })
                    .to_string(),
            )
        };
        let off = state(json!(null)).unwrap();
        assert_eq!((off.status, off.chapters), (None, Some(61)));
        assert_eq!(
            state(json!({ "status": "REPEATING", "progress": 4, "repeat": 2 })),
            Ok(ListState {
                status: Some(Repeating),
                progress: 4,
                repeat: 2,
                chapters: Some(61)
            })
        );
        assert!(state(json!({ "status": "NEW", "progress": 4 })).is_err());
        assert!(parse_state(r#"{"data":{"Media":null}}"#).is_err());
    }

    #[test]
    fn the_token_comes_from_the_fragment() {
        assert_eq!(
            anilist_token_from_callback(
                "shirox://auth#access_token=abc.def&token_type=Bearer&expires_in=31536000".into()
            ),
            Some("abc.def".into())
        );
        assert_eq!(
            anilist_token_from_callback("shirox://auth?error=access_denied".into()),
            None
        );
        assert_eq!(
            anilist_token_from_callback("shirox://auth#access_token=".into()),
            None
        );
    }
}
