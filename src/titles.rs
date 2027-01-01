//! Movies and TV shows, from Cinemeta, the open catalogue Stremio uses, which needs no key or account;
//! and the wide artwork, logo and episode names of an anime, which AniList doesn't have, from ani.zip.
//! Calls block, so apps call them off the main thread.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::Value;

const CINEMETA: &str = "https://v3-cinemeta.strem.io";
const ANI_ZIP: &str = "https://api.ani.zip/mappings";
const ROW_LENGTH: usize = 20;

#[derive(Debug, PartialEq, thiserror::Error, uniffi::Error)]
pub enum TitleError {
    #[error("{detail}")]
    Network { detail: String },
    #[error("{detail}")]
    Decode { detail: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum TitleKind {
    Movie,
    Show,
}

impl TitleKind {
    fn api(self) -> &'static str {
        match self {
            TitleKind::Movie => "movie",
            TitleKind::Show => "series",
        }
    }
}

/// A movie or show. Search answers with little more than its name; `title_details` has the rest.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct Title {
    /// IMDb's id, "tt1160419".
    pub id: String,
    pub tmdb_id: Option<String>,
    pub kind: TitleKind,
    pub name: String,
    /// "2021", or "2008–2013" for a show.
    pub year: Option<String>,
    pub poster: Option<String>,
    pub background: Option<String>,
    /// Its name as a picture without a background.
    pub logo: Option<String>,
    pub description: Option<String>,
    pub genres: Vec<String>,
    /// IMDb's, out of 10.
    pub rating: Option<String>,
    pub runtime: Option<String>,
    /// More episodes are coming.
    pub airing: bool,
    /// Without specials. Only from `title_details`.
    pub episodes: Vec<EpisodeInfo>,
}

/// What an episode is about, to go with the bare numbers most modules give.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct EpisodeInfo {
    pub season: i32,
    pub number: i32,
    pub name: Option<String>,
    pub overview: Option<String>,
    pub image: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum TitleRowKind {
    Popular,
    New,
    Action,
    Comedy,
    Drama,
    SciFi,
    Animation,
    Horror,
    Crime,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct TitleRow {
    pub kind: TitleRowKind,
    pub titles: Vec<Title>,
}

#[derive(Debug, Clone, Default, PartialEq, uniffi::Record)]
pub struct AnimeArtwork {
    pub background: Option<String>,
    /// Larger than AniList's cover.
    pub poster: Option<String>,
    pub logo: Option<String>,
    /// All in season 1: an AniList entry is one season.
    pub episodes: Vec<EpisodeInfo>,
}

// MARK: - Wire format

/// Null, empty or not a string at all counts as missing: these fields vary from title to title.
fn text<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::String(s) if !s.trim().is_empty() => Some(s),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    })
}

fn texts<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::Array(all) => all
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        _ => vec![],
    })
}

#[derive(Deserialize)]
struct RawMeta {
    id: String,
    #[serde(default, deserialize_with = "text")]
    name: Option<String>,
    #[serde(default, deserialize_with = "text")]
    moviedb_id: Option<String>,
    #[serde(default, rename = "releaseInfo", deserialize_with = "text")]
    release_info: Option<String>,
    #[serde(default, deserialize_with = "text")]
    poster: Option<String>,
    #[serde(default, deserialize_with = "text")]
    background: Option<String>,
    #[serde(default, deserialize_with = "text")]
    logo: Option<String>,
    #[serde(default, deserialize_with = "text")]
    description: Option<String>,
    #[serde(default, deserialize_with = "texts")]
    genres: Vec<String>,
    #[serde(default, rename = "imdbRating", deserialize_with = "text")]
    rating: Option<String>,
    #[serde(default, deserialize_with = "text")]
    runtime: Option<String>,
    #[serde(default, deserialize_with = "text")]
    status: Option<String>,
}

#[derive(Deserialize)]
struct RawVideo {
    #[serde(default)]
    season: Option<i32>,
    #[serde(default)]
    episode: Option<i32>,
    #[serde(default)]
    number: Option<i32>,
    #[serde(default, deserialize_with = "text")]
    name: Option<String>,
    #[serde(default, deserialize_with = "text")]
    overview: Option<String>,
    #[serde(default, deserialize_with = "text")]
    thumbnail: Option<String>,
}

#[derive(Deserialize)]
struct RawCatalog {
    #[serde(default)]
    metas: Vec<RawMeta>,
}

/// The details carry the videos beside the same fields a catalogue has. They are read apart, since
/// a popular show's catalogue entry would otherwise bring hundreds of episodes nobody looks at.
#[derive(Deserialize)]
struct RawVideos {
    #[serde(default)]
    videos: Option<Vec<RawVideo>>,
}

#[derive(Deserialize)]
struct RawDetail<T> {
    meta: T,
}

fn title(raw: RawMeta, kind: TitleKind) -> Option<Title> {
    // Some answers have ids of other catalogues, which modules can't be asked about.
    if !raw.id.starts_with("tt") {
        return None;
    }
    Some(Title {
        id: raw.id,
        tmdb_id: raw.moviedb_id,
        kind,
        name: raw.name?,
        year: raw
            .release_info
            .map(|y| y.trim_end_matches(['–', '-']).to_string()),
        poster: raw.poster,
        background: raw.background,
        logo: raw.logo,
        description: raw.description,
        genres: raw.genres,
        rating: raw.rating,
        runtime: raw.runtime,
        airing: raw.status.as_deref() == Some("Continuing"),
        episodes: vec![],
    })
}

fn decode<T: DeserializeOwned>(body: &str) -> Result<T, TitleError> {
    serde_json::from_str(body).map_err(|e| TitleError::Decode {
        detail: e.to_string(),
    })
}

fn parse_catalog(body: &str, kind: TitleKind) -> Result<Vec<Title>, TitleError> {
    let mut seen = std::collections::HashSet::new();
    Ok(decode::<RawCatalog>(body)?
        .metas
        .into_iter()
        .filter_map(|m| title(m, kind))
        // A list with a title twice would crash the grids, which tell titles apart by id.
        .filter(|t| seen.insert(t.id.clone()))
        .collect())
}

fn parse_detail(body: &str, kind: TitleKind) -> Result<Title, TitleError> {
    let raw = decode::<RawDetail<RawMeta>>(body)?.meta;
    let mut title = title(raw, kind).ok_or(TitleError::Decode {
        detail: "not a title".into(),
    })?;
    let mut episodes: Vec<EpisodeInfo> = decode::<RawDetail<RawVideos>>(body)?
        .meta
        .videos
        .unwrap_or_default()
        .into_iter()
        .filter_map(|v| {
            Some(EpisodeInfo {
                season: v.season.filter(|s| *s > 0)?,
                number: v.episode.or(v.number)?,
                name: v.name,
                overview: v.overview,
                image: v.thumbnail,
            })
        })
        .collect();
    episodes.sort_by_key(|e| (e.season, e.number));
    title.episodes = episodes;
    Ok(title)
}

fn parse_artwork(body: &str) -> Result<AnimeArtwork, TitleError> {
    let root: Value = decode(body)?;
    let image = |kind: &str| {
        root["images"]
            .as_array()?
            .iter()
            .find(|i| i["coverType"] == kind)?["url"]
            .as_str()
            .map(str::to_string)
    };
    let mut episodes: Vec<EpisodeInfo> = root["episodes"]
        .as_object()
        .into_iter()
        .flatten()
        // Specials are keyed "S1".
        .filter_map(|(key, e)| {
            let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_string);
            Some(EpisodeInfo {
                season: 1,
                number: key.parse().ok()?,
                name: text(&e["title"]["en"])
                    .or_else(|| text(&e["title"]["x-jat"]))
                    // Theirs is written with a backtick.
                    .map(|n| n.replace('`', "'")),
                overview: text(&e["overview"]),
                image: text(&e["image"]),
            })
        })
        .collect();
    episodes.sort_by_key(|e| e.number);
    Ok(AnimeArtwork {
        background: image("Fanart"),
        poster: image("Poster"),
        // Where there is no logo an icon in a box is given instead, as a JPEG.
        logo: image("Clearlogo").filter(|u| u.ends_with(".png")),
        episodes,
    })
}

// MARK: - Client

fn get(url: &str) -> Result<String, TitleError> {
    let network = |e: ureq::Error| TitleError::Network {
        detail: e.to_string(),
    };
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .build()
        .into();
    agent
        .get(url)
        .call()
        .map_err(network)?
        .body_mut()
        .read_to_string()
        .map_err(network)
}

/// A Cinemeta address, with each part escaped.
fn address(parts: &[&str]) -> String {
    let mut url = url::Url::parse(CINEMETA).expect("a fixed address");
    url.path_segments_mut()
        .expect("an address with a path")
        .extend(parts);
    url.into()
}

fn year_now() -> i32 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    crate::anilist::year_month(now).0
}

/// The rows of the Movies or Shows page. A row that couldn't be loaded is left out; all of them is
/// a failure.
#[uniffi::export]
pub fn titles_home(kind: TitleKind) -> Result<Vec<TitleRow>, TitleError> {
    use TitleRowKind::*;
    let year = year_now().to_string();
    let last = if kind == TitleKind::Movie {
        (Horror, "Horror")
    } else {
        (Crime, "Crime")
    };
    let wanted = [
        (Popular, "top", None),
        (New, "year", Some(year.as_str())),
        (Action, "top", Some("Action")),
        (Comedy, "top", Some("Comedy")),
        (Drama, "top", Some("Drama")),
        (SciFi, "top", Some("Sci-Fi")),
        (last.0, "top", Some(last.1)),
        (Animation, "top", Some("Animation")),
    ];
    let answers: Vec<_> = std::thread::scope(|scope| {
        wanted
            .map(|(row, catalog, genre)| {
                scope.spawn(move || {
                    let file =
                        genre.map_or(format!("{catalog}.json"), |g| format!("genre={g}.json"));
                    let mut parts = vec!["catalog", kind.api()];
                    if genre.is_some() {
                        parts.push(catalog);
                    }
                    parts.push(&file);
                    parse_catalog(&get(&address(&parts))?, kind).map(|mut titles| {
                        titles.truncate(ROW_LENGTH);
                        TitleRow { kind: row, titles }
                    })
                })
            })
            .into_iter()
            .map(|t| {
                t.join().unwrap_or(Err(TitleError::Decode {
                    detail: "a row failed".into(),
                }))
            })
            .collect()
    });
    let mut failure = None;
    let mut rows = vec![];
    for answer in answers {
        match answer {
            Ok(row) if !row.titles.is_empty() => rows.push(row),
            Ok(_) => {}
            Err(e) => failure = Some(e),
        }
    }
    match failure {
        Some(e) if rows.is_empty() => Err(e),
        _ => Ok(rows),
    }
}

#[uniffi::export]
pub fn titles_search(kind: TitleKind, query: String) -> Result<Vec<Title>, TitleError> {
    let file = format!("search={query}.json");
    parse_catalog(
        &get(&address(&["catalog", kind.api(), "top", &file]))?,
        kind,
    )
}

#[uniffi::export]
pub fn title_details(kind: TitleKind, id: String) -> Result<Title, TitleError> {
    parse_detail(
        &get(&address(&["meta", kind.api(), &format!("{id}.json")]))?,
        kind,
    )
}

#[uniffi::export]
pub fn anime_artwork(anilist_id: i64) -> Result<AnimeArtwork, TitleError> {
    match get(&format!("{ANI_ZIP}?anilist_id={anilist_id}")) {
        Ok(body) => parse_artwork(&body),
        Err(TitleError::Network { detail }) if detail.contains("404") => {
            Ok(AnimeArtwork::default())
        }
        Err(e) => Err(e),
    }
}

/// Which of a module's results is the title looked for: the only one whose address has its IMDb or
/// TMDB id as a part of its own. None when that leaves a doubt, for the user to choose.
#[uniffi::export]
pub fn title_result(id: String, tmdb_id: Option<String>, hrefs: Vec<String>) -> Option<u32> {
    let names = |href: &str| {
        href.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|part| part == id || Some(part) == tmdb_id.as_deref())
    };
    let mut found = hrefs.iter().enumerate().filter(|(_, h)| names(h));
    let first = found.next()?.0 as u32;
    found.next().is_none().then_some(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_catalog_keeps_imdb_titles_once() {
        let body = r#"{"metas":[
            {"id":"tt1","name":"Dune","releaseInfo":"2021","imdbRating":"8.0","genres":["Action"],"moviedb_id":438631,"videos":[{"season":"odd"}]},
            {"id":"tt1","name":"Dune again"},
            {"id":"kitsu:1","name":"Elsewhere"},
            {"id":"tt2","name":"Show","releaseInfo":"2026–","imdbRating":"","genres":null}]}"#;
        let titles = parse_catalog(body, TitleKind::Movie).unwrap();
        assert_eq!(titles.len(), 2);
        assert_eq!(titles[0].tmdb_id.as_deref(), Some("438631"));
        assert_eq!(titles[1].year.as_deref(), Some("2026"));
        assert_eq!(titles[1].rating, None);
    }

    #[test]
    fn details_have_episodes_in_order_without_specials() {
        let body = r#"{"meta":{"id":"tt9","name":"Show","status":"Continuing","videos":[
            {"season":2,"episode":1,"name":"C"},{"season":0,"episode":1,"name":"Special"},
            {"season":1,"number":2,"name":"B"},{"season":1,"episode":1,"name":"A"}]}}"#;
        let show = parse_detail(body, TitleKind::Show).unwrap();
        assert!(show.airing);
        let order: Vec<_> = show.episodes.iter().map(|e| (e.season, e.number)).collect();
        assert_eq!(order, [(1, 1), (1, 2), (2, 1)]);
        assert!(parse_detail(r#"{"meta":{"id":"tt9","name":"Film"}}"#, TitleKind::Movie).is_ok());
    }

    #[test]
    fn artwork_leaves_out_specials_and_boxed_logos() {
        let body = r#"{"images":[{"coverType":"Fanart","url":"https://a/f.jpg"},{"coverType":"Poster","url":"https://a/p.jpg"},{"coverType":"Clearlogo","url":"https://a/l.jpg"}],
            "episodes":{"10":{"title":{"en":"Ten"}},"2":{"title":{"x-jat":"Ni"},"image":"https://a/2.jpg"},"S1":{"title":{"en":"Extra"}}}}"#;
        let art = parse_artwork(body).unwrap();
        assert_eq!(art.background.as_deref(), Some("https://a/f.jpg"));
        assert_eq!(art.poster.as_deref(), Some("https://a/p.jpg"));
        assert_eq!(art.logo, None);
        assert_eq!(
            art.episodes.iter().map(|e| e.number).collect::<Vec<_>>(),
            [2, 10]
        );
        assert_eq!(parse_artwork("{}").unwrap(), AnimeArtwork::default());
    }

    #[test]
    fn a_result_is_the_title_only_without_doubt() {
        let find = |hrefs: &[&str]| {
            title_result(
                "tt11".into(),
                Some("438".into()),
                hrefs.iter().map(|h| h.to_string()).collect(),
            )
        };
        assert_eq!(
            find(&[
                "https://x/meta/movie/tt112.json",
                "https://x/meta/movie/tt11.json"
            ]),
            Some(1)
        );
        assert_eq!(find(&["/movie/4380", "/movie/438"]), Some(1));
        assert_eq!(find(&["/movie/438", "/tv/438"]), None);
        assert_eq!(find(&["/movie/dune"]), None);
    }

    #[test]
    #[ignore = "asks the real services"]
    fn live_titles() {
        for kind in [TitleKind::Movie, TitleKind::Show] {
            let rows = titles_home(kind).unwrap();
            assert_eq!(rows.len(), 8);
            println!(
                "{kind:?}: {:?}",
                rows.iter()
                    .map(|r| (r.kind, r.titles.len(), &r.titles[0].name))
                    .collect::<Vec<_>>()
            );
        }
        assert!(titles_search(TitleKind::Movie, "dune: part two / x".into()).is_ok());
        assert_eq!(
            titles_search(TitleKind::Movie, "dune".into()).unwrap()[0].id,
            "tt1160419"
        );
        assert!(
            title_details(TitleKind::Show, "tt0903747".into())
                .unwrap()
                .episodes
                .len()
                > 60
        );
        assert!(anime_artwork(171018).unwrap().logo.is_some());
        assert_eq!(anime_artwork(999_999_999).unwrap(), AnimeArtwork::default());
    }
}
