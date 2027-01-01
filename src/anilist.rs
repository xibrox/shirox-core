//! AniList's public GraphQL API: the Home rows, search and anime detail. Ported from
//! Shirox/Services/AniListService.swift. Calls block, so apps call them off the main thread.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::{Value, json};

const ENDPOINT: &str = "https://graphql.anilist.co";
const ROW_LENGTH: u32 = 20;
const SEARCH_LENGTH: u32 = 25;
/// Kept low so a rate-limited Home screen never hangs for long.
const MAX_RATE_LIMIT_RETRIES: u32 = 2;

#[derive(Debug, PartialEq, thiserror::Error, uniffi::Error)]
pub enum AniListError {
    #[error("AniList is rate limiting requests")]
    RateLimited,
    #[error("AniList answered HTTP {code}")]
    Http { code: u16 },
    /// A failure AniList explained in its response body, such as an announced outage.
    #[error("{detail}")]
    Service { code: u16, detail: String },
    #[error("{detail}")]
    GraphQl { detail: String },
    #[error("AniList returned no data")]
    NoData,
    #[error("{detail}")]
    Network { detail: String },
    #[error("{detail}")]
    Decode { detail: String },
    /// AniList refused the sign-in token (expired or revoked): the user has to sign in again.
    #[error("AniList refused the sign-in")]
    TokenRejected,
}

#[derive(Debug, Clone, PartialEq, Deserialize, uniffi::Record)]
pub struct MediaTitle {
    pub romaji: Option<String>,
    pub english: Option<String>,
    pub native: Option<String>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct MediaRelation {
    pub relation_type: String,
    pub id: i64,
    pub title: MediaTitle,
    pub cover: Option<String>,
    pub status: Option<String>,
    pub media_type: Option<String>,
    pub format: Option<String>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct Media {
    pub id: i64,
    pub id_mal: Option<i64>,
    pub title: MediaTitle,
    pub cover_large: Option<String>,
    pub cover_extra_large: Option<String>,
    pub banner_image: Option<String>,
    pub description: Option<String>,
    pub episodes: Option<i32>,
    pub chapters: Option<i32>,
    pub status: Option<String>,
    pub average_score: Option<i32>,
    pub genres: Vec<String>,
    pub season: Option<String>,
    pub season_year: Option<i32>,
    pub next_airing_episode: Option<i32>,
    pub media_type: Option<String>,
    pub format: Option<String>,
    pub relations: Vec<MediaRelation>,
}

/// Every Home row; a row AniList failed to answer comes back empty instead of failing the feed.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct HomeFeed {
    pub trending: Vec<Media>,
    pub seasonal: Vec<Media>,
    pub last_season: Vec<Media>,
    pub popular: Vec<Media>,
    pub top_rated: Vec<Media>,
}

// MARK: - Wire format

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCover {
    large: Option<String>,
    extra_large: Option<String>,
}

#[derive(Deserialize)]
struct RawAiring {
    episode: i32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEdge {
    relation_type: String,
    node: RawMedia,
}

#[derive(Deserialize)]
struct RawRelations {
    edges: Vec<RawEdge>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RawMedia {
    pub(crate) id: i64,
    id_mal: Option<i64>,
    title: MediaTitle,
    cover_image: Option<RawCover>,
    banner_image: Option<String>,
    description: Option<String>,
    episodes: Option<i32>,
    chapters: Option<i32>,
    status: Option<String>,
    average_score: Option<i32>,
    genres: Option<Vec<String>>,
    season: Option<String>,
    season_year: Option<i32>,
    next_airing_episode: Option<RawAiring>,
    #[serde(rename = "type")]
    media_type: Option<String>,
    format: Option<String>,
    relations: Option<RawRelations>,
}

impl From<RawMedia> for Media {
    fn from(raw: RawMedia) -> Self {
        let (cover_large, cover_extra_large) = raw
            .cover_image
            .map_or((None, None), |c| (c.large, c.extra_large));
        let relations = raw.relations.map_or_else(Vec::new, |r| {
            r.edges
                .into_iter()
                .map(|e| MediaRelation {
                    relation_type: e.relation_type,
                    id: e.node.id,
                    title: e.node.title,
                    cover: e.node.cover_image.and_then(|c| c.extra_large.or(c.large)),
                    status: e.node.status,
                    media_type: e.node.media_type,
                    format: e.node.format,
                })
                .collect()
        });
        Media {
            id: raw.id,
            id_mal: raw.id_mal,
            title: raw.title,
            cover_large,
            cover_extra_large,
            banner_image: raw.banner_image,
            description: raw.description,
            episodes: raw.episodes,
            chapters: raw.chapters,
            status: raw.status,
            average_score: raw.average_score,
            genres: raw.genres.unwrap_or_default(),
            season: raw.season,
            season_year: raw.season_year,
            next_airing_episode: raw.next_airing_episode.map(|a| a.episode),
            media_type: raw.media_type,
            format: raw.format,
            relations,
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct RawGraphQlError {
    message: Option<String>,
    status: Option<u16>,
}

#[derive(Deserialize)]
pub(crate) struct RawResponse<T> {
    pub(crate) data: Option<T>,
    pub(crate) errors: Option<Vec<RawGraphQlError>>,
}

#[derive(Deserialize)]
struct RawPage {
    media: Vec<RawMedia>,
}

#[derive(Deserialize)]
#[allow(non_snake_case)]
struct RawPageData {
    Page: RawPage,
}

#[derive(Deserialize)]
#[allow(non_snake_case)]
struct RawMediaData {
    Media: Option<RawMedia>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFeed {
    trending: Option<RawPage>,
    seasonal: Option<RawPage>,
    last_season: Option<RawPage>,
    popular: Option<RawPage>,
    top_rated: Option<RawPage>,
}

pub(crate) fn decode<T: for<'de> Deserialize<'de>>(
    body: &str,
) -> Result<RawResponse<T>, AniListError> {
    serde_json::from_str(body).map_err(|e| AniListError::Decode {
        detail: e.to_string(),
    })
}

fn graphql_failure(errors: &[RawGraphQlError]) -> AniListError {
    if errors.iter().any(|e| e.status == Some(403)) {
        return AniListError::Http { code: 403 };
    }
    let message = errors
        .iter()
        .filter_map(|e| e.message.as_deref())
        .collect::<Vec<_>>()
        .join(", ");
    AniListError::GraphQl { detail: message }
}

/// Errors fail a single-result query; `data` alone is not trusted when AniList also reports errors.
pub(crate) fn checked<T>(response: RawResponse<T>) -> Result<T, AniListError> {
    if let Some(errors) = response.errors.filter(|e| !e.is_empty()) {
        return Err(graphql_failure(&errors));
    }
    response.data.ok_or(AniListError::NoData)
}

fn parse_page(body: &str) -> Result<Vec<Media>, AniListError> {
    Ok(checked(decode::<RawPageData>(body)?)?
        .Page
        .media
        .into_iter()
        .map(Media::from)
        .collect())
}

fn parse_detail(body: &str) -> Result<Media, AniListError> {
    checked(decode::<RawMediaData>(body)?)?
        .Media
        .map(Media::from)
        .ok_or(AniListError::NoData)
}

/// Tolerates a partly failed feed: rows AniList filled are kept even when `errors` names others.
fn parse_home(body: &str) -> Result<HomeFeed, AniListError> {
    let response = decode::<RawFeed>(body)?;
    let Some(feed) = response.data else {
        return Err(response
            .errors
            .map_or(AniListError::NoData, |e| graphql_failure(&e)));
    };
    let row = |p: Option<RawPage>| {
        p.map_or_else(Vec::new, |p| p.media.into_iter().map(Media::from).collect())
    };
    let feed = HomeFeed {
        trending: row(feed.trending),
        seasonal: row(feed.seasonal),
        last_season: row(feed.last_season),
        popular: row(feed.popular),
        top_rated: row(feed.top_rated),
    };
    // Every list missing is no answer: taken for one, Home stayed blank until it was refreshed.
    if [
        &feed.trending,
        &feed.seasonal,
        &feed.last_season,
        &feed.popular,
        &feed.top_rated,
    ]
    .iter()
    .all(|r| r.is_empty())
    {
        return Err(response
            .errors
            .filter(|e| !e.is_empty())
            .map_or(AniListError::NoData, |e| graphql_failure(&e)));
    }
    Ok(feed)
}

/// The first non-empty `errors[].message` AniList put in a body.
fn error_message(body: &str) -> Option<String> {
    let root: Value = serde_json::from_str(body).ok()?;
    root.get("errors")?
        .as_array()?
        .iter()
        .filter_map(|e| e.get("message")?.as_str())
        .find(|m| !m.trim().is_empty())
        .map(str::to_string)
}

/// AniList switches the whole API off during stability incidents and says so in a 403 body.
/// That is not a rate limit: retrying only hammers a service that says it is down.
fn is_announced_outage(message: &str) -> bool {
    let m = message.to_lowercase();
    m.contains("api") && (m.contains("disabled") || m.contains("temporarily unavailable"))
}

enum Outcome {
    Done(String),
    Retry(Duration),
    Fail(AniListError),
}

fn classify(status: u16, body: String, retry_after: Option<f64>, attempt: u32) -> Outcome {
    match status {
        200 => Outcome::Done(body),
        429 | 403 => {
            let message = error_message(&body);
            if status == 403 && message.as_deref().is_some_and(is_announced_outage) {
                return Outcome::Fail(AniListError::Service {
                    code: 403,
                    detail: message.unwrap(),
                });
            }
            // A real rate limit, or a bare 403, which is what edge throttling looks like.
            if attempt < MAX_RATE_LIMIT_RETRIES {
                return Outcome::Retry(Duration::from_secs_f64(
                    retry_after.unwrap_or(2.0).clamp(0.5, 10.0),
                ));
            }
            Outcome::Fail(match message {
                Some(message) => AniListError::Service {
                    code: status,
                    detail: message,
                },
                None if status == 429 => AniListError::RateLimited,
                None => AniListError::Http { code: 403 },
            })
        }
        // AniList answers a bad token with 400 "Invalid token".
        400 | 401
            if error_message(&body).is_some_and(|m| m.to_lowercase().contains("invalid token")) =>
        {
            Outcome::Fail(AniListError::TokenRejected)
        }
        code => Outcome::Fail(match error_message(&body) {
            Some(message) => AniListError::Service {
                code,
                detail: message,
            },
            None => AniListError::Http { code },
        }),
    }
}

// MARK: - Seasons

/// AniList's season for a month (1-12).
fn season_of(month: u32) -> &'static str {
    match month {
        1..=3 => "WINTER",
        4..=6 => "SPRING",
        7..=9 => "SUMMER",
        _ => "FALL",
    }
}

/// The civil (year, month) of a Unix time, in UTC.
/// shortcut: UTC, not the device's time zone; the season can be a few hours early or late at a boundary.
pub(crate) fn year_month(unix_secs: i64) -> (i32, u32) {
    // Howard Hinnant's days-to-civil algorithm.
    let z = unix_secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = (yoe + era * 400 + i64::from(month <= 2)) as i32;
    (year, month)
}

/// This season and the one before it, as ((season, year), (season, year)). Winter rolls back into
/// the previous year's Fall.
fn seasons_at(unix_secs: i64) -> ((&'static str, i32), (&'static str, i32)) {
    let (year, month) = year_month(unix_secs);
    let previous = match month {
        1..=3 => ("FALL", year - 1),
        4..=6 => ("WINTER", year),
        7..=9 => ("SPRING", year),
        _ => ("SUMMER", year),
    };
    ((season_of(month), year), previous)
}

// MARK: - Display helpers

/// The first non-empty title in the order given ("english", "romaji", "native"), else any title.
#[uniffi::export]
pub fn anilist_display_title(title: &MediaTitle, priority: Vec<String>) -> Option<String> {
    let pick = |lang: &str| match lang {
        "english" => title.english.as_ref(),
        "romaji" => title.romaji.as_ref(),
        "native" => title.native.as_ref(),
        _ => None,
    };
    priority
        .iter()
        .chain(["english", "romaji", "native"].map(String::from).iter())
        .find_map(|lang| pick(lang).filter(|t| !t.is_empty()).cloned())
}

/// An AniList description as plain text: line breaks kept, other tags removed.
#[uniffi::export]
pub fn anilist_plain_description(html: String) -> String {
    let text = html.replace("<br><br>", "\n\n").replace("<br>", "\n");
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        match rest[start + 1..].find('>') {
            Some(len) if len > 0 => rest = &rest[start + len + 2..],
            _ => {
                out.push('<');
                rest = &rest[start + 1..];
            }
        }
    }
    out.push_str(rest);
    // AniList writes "<br>\n", so breaks arrive doubled; one blank line between paragraphs is enough.
    let mut text = out.trim().replace("\r\n", "\n");
    while text.contains("\n\n\n") {
        text = text.replace("\n\n\n", "\n\n");
    }
    text
}

// MARK: - Client

const MEDIA_FIELDS: &str = "id title { romaji english native } coverImage { large extraLarge } bannerImage averageScore genres description(asHtml: false)";

#[derive(uniffi::Object)]
pub struct AniListClient {
    agent: ureq::Agent,
}

impl Default for AniListClient {
    fn default() -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(15)))
            .build()
            .into();
        AniListClient { agent }
    }
}

impl AniListClient {
    fn post(&self, query: &str, variables: Value) -> Result<String, AniListError> {
        self.post_as(None, query, variables)
    }

    /// A request signed in as a user. Only the calls that need it carry the token, so a token
    /// AniList stops accepting can't break Home or search.
    pub(crate) fn post_as(
        &self,
        token: Option<&str>,
        query: &str,
        variables: Value,
    ) -> Result<String, AniListError> {
        let body = json!({ "query": query, "variables": variables });
        let mut attempt = 0;
        loop {
            let mut request = self
                .agent
                .post(ENDPOINT)
                .header("Accept", "application/json");
            if let Some(token) = token {
                request = request.header("Authorization", &format!("Bearer {token}"));
            }
            let mut response = request
                .send_json(&body)
                .map_err(|e| AniListError::Network {
                    detail: e.to_string(),
                })?;
            let status = response.status().as_u16();
            let retry_after = response
                .headers()
                .get("Retry-After")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<f64>().ok());
            let text = response
                .body_mut()
                .read_to_string()
                .map_err(|e| AniListError::Network {
                    detail: e.to_string(),
                })?;
            match classify(status, text, retry_after, attempt) {
                Outcome::Done(text) => return Ok(text),
                Outcome::Fail(error) => return Err(error),
                Outcome::Retry(wait) => {
                    std::thread::sleep(wait);
                    attempt += 1;
                }
            }
        }
    }
}

#[uniffi::export]
impl AniListClient {
    #[uniffi::constructor]
    pub fn new() -> Self {
        Self::default()
    }

    /// Every Home row in one request, through GraphQL aliases, to stay under AniList's rate limit.
    pub fn home_feed(&self) -> Result<HomeFeed, AniListError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let ((season, year), (p_season, p_year)) = seasons_at(now);
        let page = format!("Page(page: 1, perPage: {ROW_LENGTH})");
        let query = format!(
            "query ($season: MediaSeason, $year: Int, $pSeason: MediaSeason, $pYear: Int) {{
              trending: {page} {{ media(type: ANIME, sort: TRENDING_DESC, isAdult: false) {{ ...F }} }}
              seasonal: {page} {{ media(season: $season, seasonYear: $year, type: ANIME, sort: POPULARITY_DESC, isAdult: false) {{ ...F }} }}
              lastSeason: {page} {{ media(season: $pSeason, seasonYear: $pYear, type: ANIME, status: FINISHED, sort: POPULARITY_DESC, isAdult: false) {{ ...F }} }}
              popular: {page} {{ media(type: ANIME, sort: POPULARITY_DESC, isAdult: false) {{ ...F }} }}
              topRated: {page} {{ media(type: ANIME, sort: SCORE_DESC, isAdult: false) {{ ...F }} }}
            }}
            fragment F on Media {{ {MEDIA_FIELDS} }}"
        );
        let variables =
            json!({ "season": season, "year": year, "pSeason": p_season, "pYear": p_year });
        parse_home(&self.post(&query, variables)?)
    }

    pub fn search(&self, keyword: String) -> Result<Vec<Media>, AniListError> {
        let query = format!(
            "query ($search: String) {{ Page(page: 1, perPage: {SEARCH_LENGTH}) {{
              media(search: $search, type: ANIME, sort: SEARCH_MATCH, isAdult: false) {{ {MEDIA_FIELDS} }} }} }}"
        );
        parse_page(&self.post(&query, json!({ "search": keyword }))?)
    }

    /// Manga by title. Novels share the type, and often the title, so they are left out.
    pub fn search_manga(&self, keyword: String) -> Result<Vec<Media>, AniListError> {
        let query = format!(
            "query ($search: String) {{ Page(page: 1, perPage: {SEARCH_LENGTH}) {{
              media(search: $search, type: MANGA, format_not: NOVEL, sort: SEARCH_MATCH, isAdult: false) {{ {MEDIA_FIELDS} chapters }} }} }}"
        );
        parse_page(&self.post(&query, json!({ "search": keyword }))?)
    }

    pub fn detail(&self, id: i64) -> Result<Media, AniListError> {
        // An id names an anime or a manga, never both.
        let query = "query ($id: Int) { Media(id: $id) {
              id idMal title { romaji english native } coverImage { large extraLarge } bannerImage
              description(asHtml: false) episodes status nextAiringEpisode { episode } averageScore genres
              season seasonYear
              relations { edges { relationType node {
                id title { romaji english native } coverImage { large extraLarge } status type format } } } } }";
        parse_detail(&self.post(query, json!({ "id": id }))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DETAIL: &str = r#"{"data":{"Media":{"id":21,"idMal":21,"title":{"romaji":"ONE PIECE","english":"ONE PIECE","native":"ワンピース"},
        "coverImage":{"large":"l.jpg","extraLarge":"xl.jpg"},"bannerImage":"b.jpg","description":"Gol D. Roger<br><br>was <i>known</i>.",
        "episodes":null,"status":"RELEASING","nextAiringEpisode":{"episode":1150},"averageScore":88,"genres":["Action","Adventure"],
        "season":"FALL","seasonYear":1999,"relations":{"edges":[{"relationType":"SOURCE","node":{"id":30013,
        "title":{"romaji":"ONE PIECE","english":null,"native":null},"coverImage":{"large":"m.jpg","extraLarge":null},
        "status":"RELEASING","type":"MANGA","format":"MANGA"}}]}}}}"#;

    #[test]
    fn detail_maps_every_field() {
        let m = parse_detail(DETAIL).unwrap();
        assert_eq!((m.id, m.id_mal, m.episodes), (21, Some(21), None));
        assert_eq!(m.cover_extra_large.as_deref(), Some("xl.jpg"));
        assert_eq!(m.next_airing_episode, Some(1150));
        assert_eq!(m.genres, vec!["Action", "Adventure"]);
        assert_eq!(m.relations.len(), 1);
        let r = &m.relations[0];
        assert_eq!(
            (r.relation_type.as_str(), r.id, r.cover.as_deref()),
            ("SOURCE", 30013, Some("m.jpg"))
        );
        assert_eq!(r.media_type.as_deref(), Some("MANGA"));
    }

    #[test]
    fn page_with_missing_optional_fields_decodes() {
        let body = r#"{"data":{"Page":{"media":[{"id":1,"title":{"romaji":"A","english":null,"native":null}}]}}}"#;
        let media = parse_page(body).unwrap();
        assert_eq!(media[0].id, 1);
        assert!(
            media[0].genres.is_empty()
                && media[0].relations.is_empty()
                && media[0].cover_large.is_none()
        );
    }

    #[test]
    fn graphql_errors_fail_the_query() {
        let body = r#"{"data":null,"errors":[{"message":"Not Found.","status":404}]}"#;
        assert_eq!(
            parse_detail(body),
            Err(AniListError::GraphQl {
                detail: "Not Found.".into()
            })
        );
        let forbidden = r#"{"data":null,"errors":[{"message":"x","status":403}]}"#;
        assert_eq!(parse_page(forbidden), Err(AniListError::Http { code: 403 }));
        assert!(matches!(
            parse_page("<html>"),
            Err(AniListError::Decode { .. })
        ));
    }

    #[test]
    fn home_keeps_rows_that_answered() {
        let body = r#"{"data":{"trending":{"media":[{"id":5,"title":{"romaji":"T","english":null,"native":null}}]},
            "seasonal":null,"lastSeason":null,"popular":{"media":[]},"topRated":null},
            "errors":[{"message":"seasonal failed","status":500}]}"#;
        let feed = parse_home(body).unwrap();
        assert_eq!(feed.trending.len(), 1);
        assert!(feed.seasonal.is_empty() && feed.top_rated.is_empty());
        let empty = r#"{"data":{"trending":null,"seasonal":{"media":[]},"lastSeason":null,"popular":null,"topRated":null}}"#;
        assert_eq!(parse_home(empty), Err(AniListError::NoData));
        let none = r#"{"data":null,"errors":[{"message":"down","status":500}]}"#;
        assert_eq!(
            parse_home(none),
            Err(AniListError::GraphQl {
                detail: "down".into()
            })
        );
    }

    #[test]
    fn announced_outage_is_not_retried() {
        let body = r#"{"errors":[{"message":"The AniList API has been temporarily disabled due to severe stability issues","status":403}]}"#;
        match classify(403, body.into(), None, 0) {
            Outcome::Fail(AniListError::Service {
                code: 403,
                detail: message,
            }) => {
                assert!(message.contains("disabled"))
            }
            _ => panic!("an announced outage must fail at once"),
        }
    }

    #[test]
    fn rate_limits_retry_then_fail() {
        assert!(
            matches!(classify(429, String::new(), Some(1.0), 0), Outcome::Retry(d) if d == Duration::from_secs(1))
        );
        assert!(
            matches!(classify(403, String::new(), Some(999.0), 1), Outcome::Retry(d) if d == Duration::from_secs(10))
        );
        assert!(matches!(
            classify(429, String::new(), None, 2),
            Outcome::Fail(AniListError::RateLimited)
        ));
        assert!(matches!(
            classify(403, String::new(), None, 2),
            Outcome::Fail(AniListError::Http { code: 403 })
        ));
        assert!(matches!(
            classify(500, String::new(), None, 0),
            Outcome::Fail(AniListError::Http { code: 500 })
        ));
        assert!(matches!(classify(200, "ok".into(), None, 0), Outcome::Done(b) if b == "ok"));
        let invalid = r#"{"errors":[{"message":"Invalid token","status":400}],"data":null}"#;
        assert!(matches!(
            classify(400, invalid.into(), None, 0),
            Outcome::Fail(AniListError::TokenRejected)
        ));
    }

    #[test]
    fn seasons_follow_the_calendar() {
        // 2026-12-08 is Fall 2026, after Summer 2026.
        assert_eq!(
            seasons_at(1_796_688_000),
            (("FALL", 2026), ("SUMMER", 2026))
        );
        // 2026-02-01: Winter rolls back into the previous year's Fall.
        assert_eq!(
            seasons_at(1_769_904_000),
            (("WINTER", 2026), ("FALL", 2025))
        );
        assert_eq!(year_month(0), (1970, 1));
        assert_eq!(year_month(951_782_400), (2000, 2)); // 2000-02-29, a leap day
    }

    #[test]
    fn display_title_follows_priority_then_falls_back() {
        let t = MediaTitle {
            romaji: Some("Shingeki".into()),
            english: Some(String::new()),
            native: Some("進撃".into()),
        };
        assert_eq!(
            anilist_display_title(&t, vec!["english".into(), "native".into()]).as_deref(),
            Some("進撃")
        );
        assert_eq!(
            anilist_display_title(&t, vec![]).as_deref(),
            Some("Shingeki"),
            "empty English is skipped"
        );
        let none = MediaTitle {
            romaji: None,
            english: None,
            native: None,
        };
        assert_eq!(anilist_display_title(&none, vec!["english".into()]), None);
    }

    #[test]
    fn plain_description_strips_tags_and_keeps_breaks() {
        assert_eq!(
            anilist_plain_description("A<br><br>\nB<br>\nC".into()),
            "A\n\nB\n\nC"
        );
        assert_eq!(
            anilist_plain_description("A<br><br>B <i>C</i><br>D ".into()),
            "A\n\nB C\nD"
        );
        assert_eq!(
            anilist_plain_description("a <> b <".into()),
            "a <> b <",
            "like the Swift regex, an empty tag stays"
        );
    }

    /// Hits the real API: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn live_api_answers() {
        let client = AniListClient::new();
        let feed = client.home_feed().unwrap();
        assert!(!feed.trending.is_empty());
        assert!(!client.search("Frieren".into()).unwrap().is_empty());
        assert_eq!(client.detail(21).unwrap().id, 21);
    }
}
