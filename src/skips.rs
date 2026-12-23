//! Where an episode's opening, recap, credits and preview are, for skipping them. Ported from
//! SkipTimestampsService.swift: Anira first, then IntroDB and TheIntroDB for what it lacks. Calls block.

use std::time::Duration;

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, uniffi::Enum)]
pub enum SkipKind {
    Intro,
    Recap,
    Credits,
    Preview,
}

/// `end_ms` is None for one that runs to the end of the episode.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct SkipSegment {
    pub kind: SkipKind,
    pub start_ms: i64,
    pub end_ms: Option<i64>,
}

/// What is known of one episode of an AniList show, in order; empty when nothing is, or offline.
#[uniffi::export]
pub fn skip_segments(anilist_id: i64, episode: i32) -> Vec<SkipSegment> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(12)))
        .build()
        .into();
    // Best effort: an episode without times plays just as well.
    let get = |url: String| -> Value {
        agent
            .get(&url)
            .call()
            .ok()
            .and_then(|mut r| r.body_mut().read_json().ok())
            .unwrap_or_default()
    };
    let mapping = || {
        let all = get(format!(
            "https://api.anira.dev/mappings/{anilist_id}?mapping_key=anilist"
        ));
        all.get(0).cloned().unwrap_or(all)
    };
    let anira = |episode: i64| {
        parse_anira(&get(format!(
            "https://api.anira.dev/media/{anilist_id}/episodes/{episode}?mapping_key=anilist"
        )))
    };
    let episode = i64::from(episode);
    let mut found = anira(episode);
    let has = |found: &[SkipSegment], kind| found.iter().any(|s| s.kind == kind);
    // Nearly every episode has these two; a recap alone isn't worth more requests.
    if !(has(&found, SkipKind::Intro) && has(&found, SkipKind::Credits)) {
        let ids = mapping();
        let numbers = Numbers::of(&ids, episode);
        if numbers.anilist != episode {
            found = anira(numbers.anilist);
        }
        for url in backups(&ids, &numbers) {
            for segment in parse_backup(&get(url)) {
                if !has(&found, segment.kind) {
                    found.push(segment);
                }
            }
        }
    }
    found.sort_by_key(|s| s.start_ms);
    found
}

/// One episode in AniList's count and in TVDB's, where a later season goes on counting. A module may use either.
struct Numbers {
    anilist: i64,
    tvdb: i64,
}

impl Numbers {
    fn of(ids: &Value, episode: i64) -> Self {
        let offset = ids["tvdb_epoffset"].as_i64().unwrap_or(0).max(0);
        if offset > 0 && episode > offset {
            Numbers {
                anilist: episode - offset,
                tvdb: episode,
            }
        } else {
            Numbers {
                anilist: episode,
                tvdb: episode + offset,
            }
        }
    }
}

fn backups(ids: &Value, numbers: &Numbers) -> Vec<String> {
    let movie = ids["tmdb_movie_id"].as_i64();
    let place = match movie {
        Some(_) => String::new(),
        None => format!(
            "&season={}&episode={}",
            ids["tvdb_season"].as_i64().filter(|s| *s > 0).unwrap_or(1),
            numbers.tvdb
        ),
    };
    let mut urls = Vec::new();
    if let Some(imdb) = ids["imdb_id"].as_str() {
        urls.push(format!(
            "https://api.introdb.app/segments?imdb_id={imdb}{place}"
        ));
    }
    // The season and episode are TVDB's, so a show goes by its TVDB id. Movies have none.
    let id = match (movie, ids["tvdb_id"].as_i64()) {
        (Some(id), _) => Some(format!("tmdb_id={id}")),
        (None, Some(id)) => Some(format!("tvdb_id={id}")),
        (None, None) => ids["tmdb_show_id"]
            .as_i64()
            .map(|id| format!("tmdb_id={id}")),
    };
    if let Some(id) = id {
        urls.push(format!("https://api.theintrodb.org/v4/media?{id}{place}"));
    }
    urls
}

fn parse_anira(json: &Value) -> Vec<SkipSegment> {
    let skips = json["skips"].as_array().into_iter().flatten();
    skips
        .filter_map(|skip| {
            let kind = match skip["type"].as_str()? {
                "op" | "mixed-op" => SkipKind::Intro,
                "ed" | "mixed-ed" => SkipKind::Credits,
                "recap" => SkipKind::Recap,
                _ => return None,
            };
            // Milliseconds now, seconds under a shorter name before.
            let at = |ms: &str, s: &str| {
                skip[ms]
                    .as_f64()
                    .or_else(|| skip[s].as_f64().map(|s| s * 1000.0))
            };
            segment(kind, at("startMs", "start"), at("endMs", "end"))
        })
        .collect()
}

/// IntroDB gives one of each, TheIntroDB a list and other names.
fn parse_backup(json: &Value) -> Vec<SkipSegment> {
    [
        ("intro", SkipKind::Intro),
        ("recap", SkipKind::Recap),
        ("outro", SkipKind::Credits),
        ("credits", SkipKind::Credits),
        ("preview", SkipKind::Preview),
    ]
    .into_iter()
    .filter_map(|(name, kind)| {
        let found = json.get(name)?;
        let one = found.get(0).unwrap_or(found);
        if !one.is_object() {
            return None;
        }
        segment(kind, one["start_ms"].as_f64(), one["end_ms"].as_f64())
    })
    .collect()
}

/// Without a start it begins with the episode, and without an end it goes on to the last second. One
/// with neither, or that ends before it starts, says nothing.
fn segment(kind: SkipKind, start: Option<f64>, end: Option<f64>) -> Option<SkipSegment> {
    let from = start.unwrap_or(0.0).max(0.0);
    let valid = end.map_or(start.is_some(), |end| end > from);
    valid.then_some(SkipSegment {
        kind,
        start_ms: from as i64,
        end_ms: end.map(|e| e as i64),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn seg(kind: SkipKind, start_ms: i64, end_ms: Option<i64>) -> SkipSegment {
        SkipSegment {
            kind,
            start_ms,
            end_ms,
        }
    }

    #[test]
    fn reads_both_of_aniras_formats() {
        let now = json!({"skips": [{"type": "op", "startMs": 6576, "endMs": 96576}, {"type": "other", "startMs": 1, "endMs": 2}]});
        assert_eq!(parse_anira(&now), [seg(SkipKind::Intro, 6576, Some(96576))]);
        let before = json!({"skips": [{"type": "mixed-ed", "start": 1332.5, "end": 1423}]});
        assert_eq!(
            parse_anira(&before),
            [seg(SkipKind::Credits, 1332500, Some(1423000))]
        );
        assert!(parse_anira(&json!({"error": "Endpoint not found"})).is_empty());
    }

    #[test]
    fn reads_the_backups() {
        let introdb = json!({"intro": {"start_ms": 6576, "end_ms": 96576}, "recap": null, "outro": {"start_ms": 9, "end_ms": 5}});
        assert_eq!(
            parse_backup(&introdb),
            [seg(SkipKind::Intro, 6576, Some(96576))]
        );
        let theintrodb = json!({"intro": [{"start_ms": null, "end_ms": 90033}], "credits": [], "preview": [{"start_ms": 1550377, "end_ms": null}]});
        assert_eq!(
            parse_backup(&theintrodb),
            [
                seg(SkipKind::Intro, 0, Some(90033)),
                seg(SkipKind::Preview, 1550377, None)
            ]
        );
    }

    #[test]
    fn finds_an_episode_in_both_counts() {
        let ids = json!({"tvdb_epoffset": 28, "tvdb_season": 1, "tvdb_id": 7, "imdb_id": "tt1", "tmdb_movie_id": null});
        let own = Numbers::of(&ids, 2);
        assert_eq!((own.anilist, own.tvdb), (2, 30));
        let running = Numbers::of(&ids, 30);
        assert_eq!((running.anilist, running.tvdb), (2, 30));
        assert_eq!(
            backups(&ids, &own),
            [
                "https://api.introdb.app/segments?imdb_id=tt1&season=1&episode=30",
                "https://api.theintrodb.org/v4/media?tvdb_id=7&season=1&episode=30"
            ]
        );
        let movie = json!({"tmdb_movie_id": 5, "tvdb_id": 7});
        assert_eq!(
            backups(&movie, &Numbers::of(&movie, 1)),
            ["https://api.theintrodb.org/v4/media?tmdb_id=5"]
        );
    }

    #[test]
    #[ignore = "asks the real services"]
    fn finds_frierens_opening() {
        let found = skip_segments(154587, 2);
        assert_eq!(found[0], seg(SkipKind::Intro, 6576, Some(96576)));
        assert_eq!(found[1].kind, SkipKind::Credits);
    }
}
