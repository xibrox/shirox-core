//! Shirox modules: the JavaScript scrapers that find a show on a site, list its episodes and pull
//! out stream URLs. Ported from ModuleJSRunner.swift and JSEngine+Streams.swift, on QuickJS
//! instead of JavaScriptCore. Calls block (network and script), so apps call them off the main thread.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use rquickjs::{Context, Ctx, Function, Promise, Runtime, Value, promise::PromiseState};
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};

/// What Shirox sends unless told otherwise (NetworkUserAgent.standard in the Swift app).
const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
/// An untrusted module promise that never settles must not hold a call forever.
const CALL_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_LOG_LINES: usize = 300;

#[derive(Debug, PartialEq, thiserror::Error, uniffi::Error)]
pub enum ModuleError {
    #[error("{detail}")]
    Network { detail: String },
    #[error("not a module: {detail}")]
    BadManifest { detail: String },
    #[error("the module has no {name} function")]
    MissingFunction { name: String },
    #[error("{detail}")]
    Script { detail: String },
    #[error("the module took too long to answer")]
    TimedOut,
    #[error("the module's answer couldn't be read: {detail}")]
    BadResult { detail: String },
}

// MARK: - Manifest

/// A module's JSON manifest. Luna-style manifests spell `iconURL`/`scriptURL` and omit `baseUrl`.
#[derive(Debug, Clone, PartialEq, Deserialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct ModuleManifest {
    pub source_name: String,
    #[serde(alias = "iconURL")]
    pub icon_url: Option<String>,
    pub version: String,
    pub base_url: Option<String>,
    pub search_base_url: Option<String>,
    #[serde(alias = "scriptURL")]
    pub script_url: String,
    #[serde(rename = "type")]
    pub media_type: String,
    pub stream_type: Option<String>,
    pub quality: Option<String>,
    pub language: Option<String>,
    pub softsub: Option<bool>,
}

#[uniffi::export]
pub fn module_parse_manifest(json: String) -> Result<ModuleManifest, ModuleError> {
    let bad = |e: serde_json::Error| ModuleError::BadManifest {
        detail: e.to_string(),
    };
    let mut fields: Map<String, Json> = serde_json::from_str(&json).map_err(bad)?;
    // Some give both spellings, to suit every app; together they'd count as a field given twice.
    for (ours, luna) in [("iconUrl", "iconURL"), ("scriptUrl", "scriptURL")] {
        if fields.get(ours).is_some_and(|v| !v.is_null()) {
            fields.remove(luna);
        } else if fields.contains_key(luna) {
            fields.remove(ours);
        }
    }
    serde_json::from_value(Json::Object(fields)).map_err(bad)
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(30)))
        .user_agent(USER_AGENT)
        .build()
        .into()
}

/// Downloads a manifest or script.
#[uniffi::export]
pub fn module_download(url: String) -> Result<String, ModuleError> {
    let network = |e: ureq::Error| ModuleError::Network {
        detail: e.to_string(),
    };
    let mut response = agent().get(&url).call().map_err(network)?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(ModuleError::Network {
            detail: format!("HTTP {status} for {url}"),
        });
    }
    response
        .body_mut()
        .with_config()
        .limit(20 * 1024 * 1024)
        .read_to_string()
        .map_err(network)
}

// MARK: - Results

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct SearchItem {
    pub title: String,
    pub image: String,
    pub href: String,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct EpisodeLink {
    pub number: f64,
    pub href: String,
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct SubtitleTrack {
    /// None when the module gave no name; the app shows its own localized label.
    pub title: Option<String>,
    pub url: String,
    pub headers: HashMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct StreamResult {
    /// None when the module gave no name; the app labels it ("Stream 2").
    pub title: Option<String>,
    pub url: String,
    pub headers: HashMap<String, String>,
    pub subtitle: Option<String>,
    pub subtitle_headers: HashMap<String, String>,
    pub subtitles: Vec<SubtitleTrack>,
    pub details: Option<String>,
}

fn parse_array(json: &str, what: &str) -> Result<Vec<Map<String, Json>>, ModuleError> {
    let value: Json = serde_json::from_str(json).map_err(|e| ModuleError::BadResult {
        detail: format!("{what}: {e}"),
    })?;
    match value {
        Json::Array(items) => Ok(items
            .into_iter()
            .filter_map(|i| {
                if let Json::Object(o) = i {
                    Some(o)
                } else {
                    None
                }
            })
            .collect()),
        _ => Err(ModuleError::BadResult {
            detail: format!("{what}: not a list"),
        }),
    }
}

fn str_field<'a>(o: &'a Map<String, Json>, key: &str) -> Option<&'a str> {
    o.get(key)?.as_str()
}

fn non_empty(s: Option<&str>) -> Option<String> {
    s.filter(|s| !s.is_empty()).map(str::to_string)
}

/// A headers object, keeping only string values.
fn headers(value: Option<&Json>) -> HashMap<String, String> {
    value
        .and_then(Json::as_object)
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

fn is_url(s: &str) -> bool {
    url::Url::parse(s).is_ok()
}

fn parse_search(json: &str) -> Result<Vec<SearchItem>, ModuleError> {
    Ok(parse_array(json, "search")?
        .iter()
        .filter_map(|o| {
            Some(SearchItem {
                title: str_field(o, "title")?.to_string(),
                image: str_field(o, "image")?.to_string(),
                href: str_field(o, "href")?.to_string(),
            })
        })
        .collect())
}

fn parse_episodes(json: &str) -> Result<Vec<EpisodeLink>, ModuleError> {
    Ok(parse_array(json, "episodes")?
        .iter()
        .filter_map(|o| {
            Some(EpisodeLink {
                number: o.get("number").and_then(Json::as_f64).unwrap_or(0.0),
                href: str_field(o, "href")?.to_string(),
                title: non_empty(str_field(o, "title")),
            })
        })
        .collect())
}

fn parse_subtitles(value: Option<&Json>) -> Vec<SubtitleTrack> {
    let mut seen = std::collections::HashSet::new();
    value
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .filter_map(Json::as_object)
        .filter_map(|o| {
            let url = ["url", "file", "src"]
                .iter()
                .find_map(|k| str_field(o, k))
                .filter(|u| is_url(u))?;
            if !seen.insert(url.to_string()) {
                return None;
            }
            let title = ["title", "label", "lang", "language", "name"]
                .iter()
                .find_map(|k| str_field(o, k));
            Some(SubtitleTrack {
                title: title.map(str::to_string),
                url: url.to_string(),
                headers: headers(o.get("headers")),
            })
        })
        .collect()
}

// MARK: - Manga

/// One readable chapter.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct MangaChapter {
    pub href: String,
    /// None for a special the module gave no number.
    pub number: Option<f64>,
    pub label: String,
    /// The chapter's name; some modules put it in the scanlation group.
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct MangaDetails {
    pub description: String,
    pub tags: Vec<String>,
}

/// A page's picture and the headers its server expects.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct MangaPage {
    pub url: String,
    pub headers: HashMap<String, String>,
}

fn parse_manga_search(json: &str) -> Result<Vec<SearchItem>, ModuleError> {
    Ok(parse_array(json, "search")?
        .iter()
        .filter_map(|o| {
            Some(SearchItem {
                title: str_field(o, "title")?.to_string(),
                image: str_field(o, "imageURL")
                    .or(str_field(o, "image"))
                    .unwrap_or_default()
                    .to_string(),
                href: non_empty(str_field(o, "id").or(str_field(o, "href")))?,
            })
        })
        .collect())
}

fn parse_manga_details(json: &str) -> MangaDetails {
    let value: Json = serde_json::from_str(json).unwrap_or_default();
    MangaDetails {
        description: value["description"].as_str().unwrap_or_default().into(),
        tags: value["tags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t.as_str().map(str::to_string))
            .collect(),
    }
}

/// `{ "<lang>": [ [label, [{id, title?, chapter, scanlation_group}, ...]], ... ] }`. English when
/// there is one, the first version of each chapter, and oldest first whatever order the module
/// uses, so "next" is always the following one. Unnumbered specials keep their order at the end.
fn parse_chapters(json: &str) -> Result<Vec<MangaChapter>, ModuleError> {
    let value: Json = serde_json::from_str(json).map_err(|e| ModuleError::BadResult {
        detail: format!("chapters: {e}"),
    })?;
    let Some(languages) = value.as_object() else {
        return Ok(Vec::new());
    };
    let entries = languages
        .get("en")
        .or_else(|| languages.iter().min_by_key(|(k, _)| *k).map(|(_, v)| v))
        .and_then(Json::as_array);
    let mut chapters: Vec<_> = entries
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let first = entry.get(1)?.get(0)?.as_object()?;
            let label = match entry.get(0)? {
                Json::String(s) => s.clone(),
                other => other.to_string(),
            };
            let title = str_field(first, "title").unwrap_or_default();
            Some(MangaChapter {
                href: non_empty(str_field(first, "id"))?,
                number: first
                    .get("chapter")
                    .and_then(Json::as_f64)
                    .or_else(|| label.parse().ok())
                    .filter(|n: &f64| n.is_finite())
                    .map(|n| with_decimals(n, title)),
                title: non_empty(str_field(first, "title"))
                    .or(non_empty(str_field(first, "scanlation_group"))),
                label,
            })
        })
        .collect();
    chapters.sort_by(|a, b| match (a.number, b.number) {
        (Some(a), Some(b)) => a.total_cmp(&b),
        (a, b) => b.is_some().cmp(&a.is_some()),
    });
    Ok(chapters)
}

/// Some modules cut "Chapter 5.5" down to 5, which would put it before or in place of chapter 5. The
/// title has the whole number.
fn with_decimals(number: f64, title: &str) -> f64 {
    title
        .split_whitespace()
        .filter_map(|word| {
            word.trim_matches(|c: char| !c.is_ascii_digit())
                .parse()
                .ok()
        })
        .find(|n: &f64| n.trunc() == number)
        .unwrap_or(number)
}

/// Pages are addresses, or `{url, headers}`. Picture servers often check that the request comes
/// from the site itself, so its address goes along as the Referer unless the module says otherwise.
fn parse_pages(json: &str, manga_url: &str) -> Result<Vec<MangaPage>, ModuleError> {
    let value: Json = serde_json::from_str(json).map_err(|e| ModuleError::BadResult {
        detail: format!("pages: {e}"),
    })?;
    let site = url::Url::parse(manga_url)
        .ok()
        .filter(|u| u.has_host())
        .map(|u| format!("{}/", u.origin().ascii_serialization()));
    let page = |item: &Json| {
        let url = non_empty(item.as_str().or(item["url"].as_str()))?;
        let mut headers = headers(item.get("headers"));
        let defaults = [
            ("Referer", site.as_deref()),
            ("User-Agent", Some(USER_AGENT)),
        ];
        for (name, value) in defaults {
            if let Some(value) = value
                && !headers.keys().any(|k| k.eq_ignore_ascii_case(name))
            {
                headers.insert(name.into(), value.into());
            }
        }
        Some(MangaPage { url, headers })
    };
    match value {
        Json::Array(items) => Ok(items.iter().filter_map(page).collect()),
        _ => Err(ModuleError::BadResult {
            detail: "pages: not a list".into(),
        }),
    }
}

/// A module's `extractStreamUrl` answer: a bare URL, or an object with `streams` (objects or
/// strings) or `stream` (string or object), plus subtitles.
fn parse_streams(answer: &str) -> Result<Vec<StreamResult>, ModuleError> {
    let trimmed = answer.trim();
    let plain = |url: &str, title: Option<&str>, headers: HashMap<String, String>| StreamResult {
        title: title.map(str::to_string),
        url: url.to_string(),
        headers,
        subtitle: None,
        subtitle_headers: HashMap::new(),
        subtitles: Vec::new(),
        details: None,
    };
    if !trimmed.starts_with('{') && is_url(trimmed) {
        return Ok(vec![plain(trimmed, None, HashMap::new())]);
    }
    let obj: Map<String, Json> =
        serde_json::from_str(trimmed).map_err(|e| ModuleError::BadResult {
            detail: format!("streams: {e}"),
        })?;
    let subtitle = non_empty(str_field(&obj, "subtitle").or(str_field(&obj, "subtitles")));
    let subtitle_headers = headers(obj.get("subtitleHeaders"));
    let subtitles = parse_subtitles(obj.get("allSubtitles"));

    let mut results = Vec::new();
    let mut seen = std::collections::HashSet::new();
    match (obj.get("streams"), obj.get("stream")) {
        (Some(Json::Array(streams)), _) => {
            for stream in streams {
                let (url, title, hdrs, details) = match stream {
                    Json::String(url) => (url.as_str(), None, HashMap::new(), None),
                    Json::Object(o) => {
                        let Some(url) = str_field(o, "streamUrl").or(str_field(o, "url")) else {
                            continue;
                        };
                        (
                            url,
                            str_field(o, "title"),
                            headers(o.get("headers")),
                            non_empty(str_field(o, "details")),
                        )
                    }
                    _ => continue,
                };
                if is_url(url) && seen.insert(url.to_string()) {
                    results.push(StreamResult {
                        details,
                        ..plain(url, title, hdrs)
                    });
                }
            }
        }
        (_, Some(Json::String(url))) if is_url(url) => {
            results.push(plain(url, None, HashMap::new()))
        }
        (_, Some(Json::Object(o))) => {
            if let Some(url) = str_field(o, "url").filter(|u| is_url(u)) {
                results.push(plain(url, None, headers(o.get("headers"))));
            }
        }
        _ => {}
    }
    for result in &mut results {
        result.subtitle = subtitle.clone();
        result.subtitle_headers = subtitle_headers.clone();
        result.subtitles = subtitles.clone();
    }
    Ok(results)
}

// MARK: - The script's world

/// The globals modules expect, as the Swift app gives them: fetchv2 and its fetch/soraFetch
/// aliases, console, timers, Sora's checks and the HTML helpers. Native pieces are `__shirox*`.
const PRELUDE: &str = r#"
(function (g) {
    function show(x) {
        if (typeof x === 'string') return x;
        try { return JSON.stringify(x); } catch (e) { return String(x); }
    }
    function line(args) { return Array.prototype.map.call(args, show).join(' '); }
    g.console = {
        log: function () { __shiroxLog('log', line(arguments)); },
        debug: function () { __shiroxLog('log', line(arguments)); },
        info: function () { __shiroxLog('log', line(arguments)); },
        warn: function () { __shiroxLog('warn', line(arguments)); },
        error: function () { __shiroxLog('error', line(arguments)); }
    };

    var alphabet = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
    var lookup = {};
    for (var i = 0; i < alphabet.length; i++) lookup[alphabet.charAt(i)] = i;
    function fromBase64(text) {
        var clean = text.replace(/=+$/, '');
        var out = new Uint8Array(Math.floor(clean.length * 3 / 4));
        var bits = 0, value = 0, at = 0;
        for (var i = 0; i < clean.length; i++) {
            value = (value << 6) | lookup[clean.charAt(i)];
            bits += 6;
            if (bits >= 8) { bits -= 8; out[at++] = (value >> bits) & 0xff; }
        }
        return out;
    }
    function fromText(text) {
        var out = [];
        for (var i = 0; i < text.length; i++) {
            var c = text.charCodeAt(i);
            if (c >= 0xd800 && c < 0xdc00 && i + 1 < text.length) {
                c = 0x10000 + ((c - 0xd800) << 10) + (text.charCodeAt(++i) - 0xdc00);
            }
            if (c < 0x80) out.push(c);
            else if (c < 0x800) out.push(0xc0 | (c >> 6), 0x80 | (c & 0x3f));
            else if (c < 0x10000) out.push(0xe0 | (c >> 12), 0x80 | ((c >> 6) & 0x3f), 0x80 | (c & 0x3f));
            else out.push(0xf0 | (c >> 18), 0x80 | ((c >> 12) & 0x3f), 0x80 | ((c >> 6) & 0x3f), 0x80 | (c & 0x3f));
        }
        return new Uint8Array(out);
    }
    function response(r) {
        function bytes() { return r.raw != null ? fromBase64(r.raw) : fromText(r.body); }
        return {
            status: r.status,
            ok: r.status >= 200 && r.status < 300,
            url: r.url,
            headers: r.headers,
            text: function () { return r.body; },
            json: function () {
                try { return JSON.parse(r.body); }
                catch (e) { console.log('[fetchv2] json(): ' + e); return undefined; }
            },
            bytes: function () { return Promise.resolve(bytes()); },
            arrayBuffer: function () { return Promise.resolve(bytes().buffer); }
        };
    }

    // Requests and page loads run beside the script; this waits for the answer of one.
    var later = function (fn, ms) { g.setTimeout(fn, ms); };
    function answered(id, done) {
        var answer = __shiroxTake(id);
        if (answer == null) later(function () { answered(id, done); }, 10); else done(answer);
    }
    // A module can ask for a hundred pages at once; that many threads are too much for a TV.
    var waiting = [], running = 0;
    function next() {
        while (running < 8 && waiting.length) { running++; waiting.shift()(); }
    }

    g.fetchv2 = function (url, headers, method, body, extra) {
        var h = headers || {}, m = method || 'GET', b = body || null;
        if (typeof headers === 'boolean' || typeof headers === 'string') {
            h = {};
        } else if (typeof headers === 'object' && headers !== null && (headers.method || headers.headers || headers.body || headers.impersonate !== undefined || headers.engine !== undefined)) {
            h = headers.headers || {};
            m = headers.method || (typeof method === 'string' ? method : 'GET');
            b = headers.body || (typeof body === 'string' ? body : null);
        } else if (typeof method === 'boolean') {
            m = 'GET';
        } else if (typeof body === 'boolean') {
            b = null;
        }
        if (typeof b === 'object' && b !== null) b = JSON.stringify(b);
        return new Promise(function (resolve, reject) {
            waiting.push(function () {
                answered(__shiroxFetch(String(url), JSON.stringify(h || {}), String(m), b == null ? null : String(b)), function (answer) {
                    running--;
                    next();
                    var r = JSON.parse(answer);
                    if (r.error) reject(r.error); else resolve(response(r));
                });
            });
            next();
        });
    };
    // Shirox's own soraFetch, not a module's global of that name: a module that defines its own
    // soraFetch and falls back to fetch on failure would otherwise bounce between the two forever.
    var shiroxFetchV2 = g.fetchv2;
    function shiroxSoraFetch(url, options) {
        var headers = {}, method = 'GET', body = null;
        if (options && typeof options === 'object') {
            headers = options.headers || {};
            method = options.method || 'GET';
            body = options.body || null;
        }
        return shiroxFetchV2(url, headers, method, body);
    }
    g.soraFetch = shiroxSoraFetch;
    g.fetch = function (url, options) { return shiroxSoraFetch(url, options); };

    // networkFetch loads a page in the app's hidden web view and answers with the addresses it
    // requested. It runs beside the script, so several at once don't wait for each other.
    function webFetch(url, o) {
        return new Promise(function (resolve, reject) {
            var id = __shiroxWebStart(String(url || ''), JSON.stringify(o));
            if (id < 0) { reject('networkFetch (a hidden web view) is not available on this platform'); return; }
            answered(id, function (answer) {
                var r;
                try { r = JSON.parse(answer); } catch (e) { reject('networkFetch: ' + e); return; }
                r.requests = r.requests || [];
                resolve({
                    url: r.url || url, requests: r.requests, html: r.html || null, cookies: r.cookies || null,
                    success: !!r.success, error: r.error || null, totalRequests: r.requests.length,
                    cutoffTriggered: !!r.cutoffUrl, cutoffUrl: r.cutoffUrl || null,
                    htmlCaptured: !!r.html, cookiesCaptured: !!r.cookies,
                    elementsClicked: r.elementsClicked || [], waitResults: r.waitResults || {}
                });
            });
        });
    }
    function list(x) { return x == null ? [] : Array.isArray(x) ? x : [x]; }
    function webOptions(o, more) {
        o = Object.assign({}, o || {}, more || {});
        return {
            timeoutSeconds: +o.timeoutSeconds || 10,
            headers: o.headers || {},
            cutoff: o.cutoff || null,
            returnHTML: !!o.returnHTML,
            returnCookies: o.returnCookies !== undefined ? !!o.returnCookies : true,
            clickSelectors: list(o.clickSelectors),
            waitForSelectors: list(o.waitForSelectors),
            maxWaitTime: +o.maxWaitTime || 5,
            htmlContent: o.htmlContent || null
        };
    }
    g.networkFetch = function (url, options, headers, cutoff) {
        if (typeof options === 'number') options = { timeoutSeconds: options, headers: headers, cutoff: cutoff };
        return webFetch(url, webOptions(options));
    };
    g.networkFetchWithHTML = function (url, seconds) {
        return webFetch(url, webOptions({ timeoutSeconds: seconds, returnHTML: true }));
    };
    g.networkFetchWithCutoff = function (url, cutoff, seconds) {
        return webFetch(url, webOptions({ timeoutSeconds: seconds, cutoff: cutoff }));
    };
    g.networkFetchWithClicks = function (url, clicks, options) {
        return webFetch(url, webOptions(options, { clickSelectors: clicks }));
    };
    g.networkFetchWithWaitAndClick = function (url, waits, clicks, options) {
        return webFetch(url, webOptions(options, { waitForSelectors: waits, clickSelectors: clicks }));
    };
    g.networkFetchFromHTML = function (html, options) {
        return webFetch('', webOptions(options, { htmlContent: html }));
    };
    g.networkFetchSimple = function (url, options) {
        if (typeof options === 'number') options = { timeoutSeconds: options };
        options = options || {};
        return webFetch(url, webOptions({
            timeoutSeconds: options.timeoutSeconds || 5, headers: options.headers,
            htmlContent: options.htmlContent, returnCookies: false
        }));
    };
    g.networkFetchSimpleFromHTML = function (html, options) {
        return g.networkFetchSimple('', Object.assign({}, options || {}, { htmlContent: html }));
    };

    g.btoa = function (s) { return __shiroxBtoa(String(s)); };
    g.atob = function (s) { return __shiroxAtob(String(s)); };

    // A 16-character string with every letter of "cranci", which Sora's module check wants.
    g._0xB4F2 = function () { return 'shirox-cranci-10'; };
    g.sendLog = function (msg) { console.log('[Module] ' + msg); };

    var timers = [], nextTimer = 1;
    g.setTimeout = function (fn, ms) {
        var id = nextTimer++;
        timers.push({ id: id, due: Date.now() + (+ms || 0), fn: fn, args: Array.prototype.slice.call(arguments, 2) });
        return id;
    };
    g.setInterval = function (fn, ms) {
        var id = nextTimer++, every = Math.max(+ms || 0, 16);
        timers.push({ id: id, due: Date.now() + every, fn: fn, args: [], every: every });
        return id;
    };
    g.clearTimeout = g.clearInterval = function (id) {
        timers = timers.filter(function (t) { return t.id !== id; });
    };
    // Runs the next due timer: -1 when none are left, else how many ms until one is due (0 = ran one).
    g.__shiroxNextTimer = function () {
        if (!timers.length) return -1;
        timers.sort(function (a, b) { return a.due - b.due; });
        var t = timers[0], wait = t.due - Date.now();
        if (wait > 0) return wait;
        timers.shift();
        if (t.every) { t.due = Date.now() + t.every; timers.push(t); }
        if (typeof t.fn === 'function') t.fn.apply(null, t.args);
        return 0;
    };

    g.getElementsByTag = function (html, tag) {
        var regex = new RegExp('<' + tag + '[^>]*>([\\s\\S]*?)</' + tag + '>', 'gi');
        var matches = [], match;
        while ((match = regex.exec(html)) !== null) { matches.push(match[0]); }
        return matches;
    };
    g.getAttribute = function (element, attr) {
        var match = element.match(new RegExp(attr + '=["\'](.+?)["\']'));
        return match ? match[1] : '';
    };
    g.getInnerText = function (element) { return element.replace(/<[^>]*>/g, '').trim(); };
    g.stripHtml = function (html) { return html.replace(/<[^>]*>/g, ''); };
})(globalThis);
"#;

/// What a browser page earned by passing a site's Cloudflare check. Cloudflare ties the pass to the
/// User-Agent, so both are sent together.
#[derive(Clone)]
struct Clearance {
    cookies: String,
    user_agent: String,
}

// shortcut: kept in memory, so a site asks again after a restart; save it if that gets tiresome.
static CLEARANCES: LazyLock<Mutex<HashMap<String, Clearance>>> = LazyLock::new(Mutex::default);

fn clearances() -> std::sync::MutexGuard<'static, HashMap<String, Clearance>> {
    CLEARANCES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Uses a check the user passed in a browser page for every module request to `host`.
#[uniffi::export]
pub fn module_set_clearance(host: String, cookies: String, user_agent: String) {
    clearances().insert(
        host.to_lowercase(),
        Clearance {
            cookies,
            user_agent,
        },
    );
}

fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_lowercase))
        .unwrap_or_default()
}

/// Sends one request, as the browser that passed the site's check if there is a `clearance`.
fn send(
    agent: &ureq::Agent,
    url: &str,
    headers: &Map<String, Json>,
    method: &str,
    body: Option<&str>,
    clearance: Option<&Clearance>,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    let mut builder = ureq::http::Request::builder()
        .method(method.to_uppercase().as_str())
        .uri(url);
    let mut cookies = clearance.map(|c| c.cookies.clone()).unwrap_or_default();
    for (key, value) in headers {
        let value = match value {
            Json::String(s) => s.clone(),
            Json::Null => continue,
            other => other.to_string(),
        };
        // Swift's modules pass "impersonate" in headers to pick a TLS fingerprint; not a real header.
        if key.eq_ignore_ascii_case("impersonate") {
            continue;
        }
        if clearance.is_some() && key.eq_ignore_ascii_case("user-agent") {
            continue;
        }
        if clearance.is_some() && key.eq_ignore_ascii_case("cookie") {
            if !value.is_empty() {
                cookies = [value, cookies].join("; ");
            }
            continue;
        }
        builder = builder.header(key.as_str(), value);
    }
    if let Some(clearance) = clearance {
        builder = builder.header("User-Agent", &clearance.user_agent);
        if !cookies.is_empty() {
            builder = builder.header("Cookie", cookies);
        }
    }
    match body {
        Some(body) => builder
            .body(body.to_string())
            .map_err(|e| e.to_string())
            .and_then(|r| agent.run(r).map_err(|e| e.to_string())),
        None => builder
            .body(())
            .map_err(|e| e.to_string())
            .and_then(|r| agent.run(r).map_err(|e| e.to_string())),
    }
}

/// One HTTP request for a script, answered as JSON the prelude turns into a response object. An
/// address behind a Cloudflare check that isn't passed goes into `wall`, for the user to pass.
fn fetch_for_script(
    agent: &ureq::Agent,
    url: &str,
    headers_json: &str,
    method: &str,
    body: Option<String>,
    wall: &Mutex<Option<String>>,
) -> String {
    let fail = |detail: String| json!({ "error": detail }).to_string();
    let headers: Map<String, Json> = serde_json::from_str(headers_json).unwrap_or_default();
    let mut target = url.to_string();
    let mut response = loop {
        let used = clearances().get(&host_of(&target)).cloned();
        let response = match send(
            agent,
            &target,
            &headers,
            method,
            body.as_deref(),
            used.as_ref(),
        ) {
            Ok(r) => r,
            Err(e) => return fail(e),
        };
        // How Cloudflare marks a check page, whatever its status and text.
        if !response
            .headers()
            .get("cf-mitigated")
            .is_some_and(|v| v == "challenge")
        {
            break response;
        }
        let walled = ureq::ResponseExt::get_uri(&response).to_string();
        let host = host_of(&walled);
        // A redirect led to a site whose check is already passed: ask it directly, as that browser.
        if host != host_of(&target) && clearances().contains_key(&host) {
            target = walled;
            continue;
        }
        // A pass that was used and refused has run out.
        clearances().remove(&host);
        wall.lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert(walled);
        break response;
    };
    let status = response.status().as_u16();
    let final_url = ureq::ResponseExt::get_uri(&response).to_string();
    let mut response_headers = Map::new();
    for (name, value) in response.headers() {
        if let Ok(v) = value.to_str() {
            response_headers.insert(name.to_string(), Json::String(v.to_string()));
        }
    }
    let bytes = match response
        .body_mut()
        .with_config()
        .limit(50 * 1024 * 1024)
        .read_to_vec()
    {
        Ok(b) => b,
        Err(e) => return fail(e.to_string()),
    };
    // Binary bodies also travel as base64, so bytes()/arrayBuffer() get them unchanged.
    let (body, raw) = match String::from_utf8(bytes) {
        Ok(text) => (text, Json::Null),
        Err(e) => {
            let bytes = e.into_bytes();
            (
                String::from_utf8_lossy(&bytes).into_owned(),
                Json::String(BASE64.encode(&bytes)),
            )
        }
    };
    json!({ "status": status, "url": final_url, "headers": response_headers, "body": body, "raw": raw }).to_string()
}

/// The app's hidden web view, for modules that need a real page load.
#[uniffi::export(with_foreign)]
pub trait WebFetcher: Send + Sync {
    /// Loads a page and answers as JSON (`url`, `requests`, `html`, `cookies`, `success`, `error`,
    /// `cutoffUrl`, `elementsClicked`, `waitResults`). `options` is the JSON the prelude's
    /// `webOptions` builds. Blocks, on a thread of its own.
    fn fetch(&self, url: String, options: String) -> String;
}

/// Requests and page loads a script has started: none while loading, the answer once done.
#[derive(Clone, Default)]
struct Loads {
    answers: Arc<Mutex<HashMap<i32, Option<String>>>>,
    next_id: Arc<AtomicI32>,
}

impl Loads {
    fn start(&self, work: impl FnOnce() -> String + Send + 'static) -> i32 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let answers = self.answers.clone();
        let put = move |answer| {
            answers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id, answer)
        };
        put(None);
        std::thread::spawn(move || put(Some(work())));
        id
    }

    fn take(&self, id: i32) -> Option<String> {
        let mut answers = self.answers.lock().unwrap_or_else(|e| e.into_inner());
        let answer = answers.get_mut(&id)?.take()?;
        answers.remove(&id);
        Some(answer)
    }
}

fn install_loads(
    ctx: &Ctx<'_>,
    web: Option<Arc<dyn WebFetcher>>,
    wall: Arc<Mutex<Option<String>>>,
) -> rquickjs::Result<()> {
    let globals = ctx.globals();
    let agent = agent();
    let loads = Loads::default();
    let requests = loads.clone();
    globals.set(
        "__shiroxFetch",
        Function::new(
            ctx.clone(),
            move |url: String, headers: String, method: String, body: Option<String>| {
                let (agent, wall) = (agent.clone(), wall.clone());
                requests
                    .start(move || fetch_for_script(&agent, &url, &headers, &method, body, &wall))
            },
        )?,
    )?;
    let pages = loads.clone();
    globals.set(
        "__shiroxWebStart",
        Function::new(ctx.clone(), move |url: String, options: String| -> i32 {
            let Some(web) = web.clone() else { return -1 };
            pages.start(move || web.fetch(url, options))
        })?,
    )?;
    globals.set(
        "__shiroxTake",
        Function::new(ctx.clone(), move |id: i32| loads.take(id))?,
    )
}

fn install_natives(ctx: &Ctx<'_>, logs: Arc<Mutex<VecDeque<String>>>) -> rquickjs::Result<()> {
    let globals = ctx.globals();
    globals.set(
        "__shiroxLog",
        Function::new(ctx.clone(), move |level: String, message: String| {
            let mut logs = logs.lock().unwrap_or_else(|e| e.into_inner());
            if logs.len() >= MAX_LOG_LINES {
                logs.pop_front();
            }
            logs.push_back(format!("[{level}] {message}"));
        })?,
    )?;
    // Like the Swift app: btoa encodes the string's UTF-8, atob decodes to UTF-8 text.
    globals.set(
        "__shiroxBtoa",
        Function::new(ctx.clone(), |s: String| BASE64.encode(s.as_bytes()))?,
    )?;
    globals.set(
        "__shiroxAtob",
        Function::new(ctx.clone(), |s: String| {
            BASE64
                .decode(s.trim())
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .unwrap_or_default()
        })?,
    )?;
    Ok(())
}

fn exception_text<'js>(ctx: &Ctx<'js>, error: rquickjs::Error) -> String {
    if let rquickjs::Error::Exception = error {
        let thrown = ctx.catch();
        if let Some(e) = thrown.as_exception() {
            let stack = e.stack().map(|s| format!("\n{s}")).unwrap_or_default();
            return format!("{}{stack}", e.message().unwrap_or_default());
        }
        return value_text(ctx, thrown).unwrap_or_else(|| "unknown script error".into());
    }
    error.to_string()
}

/// A script value as the text the app parses: strings as they are, anything else as JSON.
fn value_text<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> Option<String> {
    if let Some(s) = value.as_string() {
        return s.to_string().ok();
    }
    if value.is_undefined() || value.is_null() {
        return None;
    }
    ctx.json_stringify(value)
        .ok()
        .flatten()
        .and_then(|s| s.to_string().ok())
}

fn settled<'js>(ctx: &Ctx<'js>, promise: &Promise<'js>) -> Result<String, ModuleError> {
    match promise.result::<Value>() {
        Some(Ok(value)) => Ok(value_text(ctx, value).unwrap_or_default()),
        Some(Err(e)) => Err(ModuleError::Script {
            detail: exception_text(ctx, e),
        }),
        None => Err(ModuleError::Script {
            detail: "promise still pending".into(),
        }),
    }
}

/// Runs the script's queued jobs and due timers until `promise` settles.
fn drive<'js>(
    ctx: &Ctx<'js>,
    promise: &Promise<'js>,
    function: &str,
    deadline: Instant,
) -> Result<String, ModuleError> {
    let script = |detail: String| ModuleError::Script { detail };
    let next_timer: Function = ctx
        .globals()
        .get("__shiroxNextTimer")
        .map_err(|e| script(e.to_string()))?;
    loop {
        // A job that throws is a rejected promise somewhere; the module's own promise reports it.
        while ctx.drain_jobs().is_err() {}
        if promise.state() != PromiseState::Pending {
            return settled(ctx, promise);
        }
        if Instant::now() >= deadline {
            return Err(ModuleError::TimedOut);
        }
        let wait: f64 = next_timer
            .call(())
            .map_err(|e| script(exception_text(ctx, e)))?;
        if wait < 0.0 {
            return Err(script(format!(
                "{function} never finished: its promise can't settle"
            )));
        }
        if wait > 0.0 {
            let left = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(Duration::from_secs_f64(wait / 1000.0).min(left));
        }
    }
}

// MARK: - Runner

/// One loaded module script in its own JavaScript runtime, with its own cookies.
#[derive(uniffi::Object)]
pub struct ModuleRunner {
    // Kept alive for the context, which runs on it.
    _runtime: Runtime,
    context: Context,
    /// When the script now running is stopped, even in the middle of a loop.
    deadline: Arc<Mutex<Instant>>,
    time_limit: Duration,
    logs: Arc<Mutex<VecDeque<String>>>,
    wall: Arc<Mutex<Option<String>>>,
}

impl ModuleRunner {
    /// Calls a module function and waits for its answer. The context lock makes calls take turns.
    fn call(&self, function: &str, argument: &str) -> Result<String, ModuleError> {
        self.context.with(|ctx| {
            let deadline = Instant::now() + self.time_limit;
            *self.deadline.lock().unwrap_or_else(|e| e.into_inner()) = deadline;
            let f: Value = ctx
                .globals()
                .get(function)
                .map_err(|e| ModuleError::Script {
                    detail: e.to_string(),
                })?;
            let Some(f) = f.as_function() else {
                return Err(ModuleError::MissingFunction {
                    name: function.to_string(),
                });
            };
            let value: Value = f.call((argument,)).map_err(|e| {
                if Instant::now() >= deadline {
                    return ModuleError::TimedOut;
                }
                ModuleError::Script {
                    detail: exception_text(&ctx, e),
                }
            })?;
            match value.as_promise() {
                Some(promise) => drive(&ctx, promise, function, deadline),
                // A synchronous module function returns its answer directly.
                None => Ok(value_text(&ctx, value).unwrap_or_default()),
            }
        })
    }
}

#[uniffi::export]
impl ModuleRunner {
    /// Loads a module's script. A script that throws while loading still loads, as in the Swift
    /// app: its functions may work anyway, and the error is in `take_logs()`. Without `web`,
    /// `networkFetch` is refused.
    #[uniffi::constructor]
    pub fn new(script: String, web: Option<Arc<dyn WebFetcher>>) -> Result<Self, ModuleError> {
        let setup = |e: rquickjs::Error| ModuleError::Script {
            detail: e.to_string(),
        };
        let runtime = Runtime::new().map_err(setup)?;
        runtime.set_memory_limit(256 * 1024 * 1024);
        runtime.set_max_stack_size(1024 * 1024);
        let deadline = Arc::new(Mutex::new(Instant::now() + CALL_TIMEOUT));
        let limit = deadline.clone();
        runtime.set_interrupt_handler(Some(Box::new(move || {
            Instant::now() >= *limit.lock().unwrap_or_else(|e| e.into_inner())
        })));
        let context = Context::full(&runtime).map_err(setup)?;
        let logs = Arc::new(Mutex::new(VecDeque::new()));
        let wall = Arc::new(Mutex::new(None));
        context.with(|ctx| {
            install_natives(&ctx, logs.clone()).map_err(setup)?;
            install_loads(&ctx, web, wall.clone()).map_err(setup)?;
            ctx.eval::<(), _>(PRELUDE)
                .map_err(|e| ModuleError::Script {
                    detail: exception_text(&ctx, e),
                })?;
            if let Err(e) = ctx.eval::<(), _>(script) {
                let detail = exception_text(&ctx, e);
                logs.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push_back(format!("[error] script load: {detail}"));
            }
            Ok::<_, ModuleError>(())
        })?;
        Ok(ModuleRunner {
            _runtime: runtime,
            context,
            deadline,
            time_limit: CALL_TIMEOUT,
            logs,
            wall,
        })
    }

    pub fn search(&self, keyword: String) -> Result<Vec<SearchItem>, ModuleError> {
        parse_search(&self.call("searchResults", &keyword)?)
    }

    pub fn episodes(&self, url: String) -> Result<Vec<EpisodeLink>, ModuleError> {
        parse_episodes(&self.call("extractEpisodes", &url)?)
    }

    pub fn streams(&self, episode_url: String) -> Result<Vec<StreamResult>, ModuleError> {
        parse_streams(&self.call("extractStreamUrl", &episode_url)?)
    }

    pub fn manga_search(&self, keyword: String) -> Result<Vec<SearchItem>, ModuleError> {
        parse_manga_search(&self.call("searchResults", &keyword)?)
    }

    pub fn manga_details(&self, url: String) -> Result<MangaDetails, ModuleError> {
        Ok(parse_manga_details(&self.call("extractDetails", &url)?))
    }

    /// A manga's chapters, oldest first.
    pub fn chapters(&self, url: String) -> Result<Vec<MangaChapter>, ModuleError> {
        parse_chapters(&self.call("extractChapters", &url)?)
    }

    pub fn pages(
        &self,
        chapter_url: String,
        manga_url: String,
    ) -> Result<Vec<MangaPage>, ModuleError> {
        parse_pages(&self.call("extractImages", &chapter_url)?, &manga_url)
    }

    /// The address a request since the last call stopped at because its site wants a Cloudflare
    /// check. Once the user passes it, `module_set_clearance` lets the module through.
    pub fn take_wall(&self) -> Option<String> {
        self.wall.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// The script's console output since the last call, oldest first.
    pub fn take_logs(&self) -> Vec<String> {
        self.logs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runner(script: &str) -> ModuleRunner {
        ModuleRunner::new(script.into(), None).unwrap()
    }

    #[test]
    fn an_endless_script_is_stopped_and_the_module_still_works() {
        let mut runner = runner(
            r#"function searchResults(q) { while (q === "loop") {} return "[]"; }
            async function extractEpisodes(u) { await null; while (u === "loop") {} return "[]"; }
            function extractStreamUrl(u) {
                return new Promise(() => { (function again() { Promise.resolve().then(again); })(); });
            }"#,
        );
        runner.time_limit = Duration::from_millis(200);
        assert_eq!(runner.search("loop".into()), Err(ModuleError::TimedOut));
        assert!(runner.episodes("loop".into()).is_err());
        assert!(runner.streams("x".into()).is_err());
        assert_eq!(runner.search("x".into()), Ok(vec![]));
        assert_eq!(runner.episodes("x".into()), Ok(vec![]));
    }

    #[test]
    fn chapters_keep_their_decimals_and_order() {
        let json = r#"{"en": [["6", [{"id": "/6", "title": "Chapter 6", "chapter": 6}]],
            ["5", [{"id": "/5.5", "title": "Chapter 5.5", "chapter": 5}]],
            ["5", [{"id": "/5", "title": "Chapter 5", "chapter": 5}]],
            ["4", [{"id": "/4", "title": "Volume 2 Chapter 4.", "chapter": 4}]],
            ["3", [{"id": "/3", "title": "The End", "chapter": 3}]]]}"#;
        let chapters = parse_chapters(json).unwrap();
        let found: Vec<_> = chapters
            .iter()
            .map(|c| (c.href.as_str(), c.number))
            .collect();
        let expected = [
            ("/3", 3.0),
            ("/4", 4.0),
            ("/5", 5.0),
            ("/5.5", 5.5),
            ("/6", 6.0),
        ];
        assert_eq!(found, expected.map(|(href, n)| (href, Some(n))));
    }

    #[test]
    fn reads_a_manifest_with_both_spellings() {
        let both = r#"{"sourceName":"A","version":"1","type":"anime","iconUrl":null,"iconURL":"i","scriptUrl":"s","scriptURL":"other"}"#;
        let m = module_parse_manifest(both.into()).unwrap();
        assert_eq!((m.icon_url.as_deref(), &*m.script_url), (Some("i"), "s"));
    }

    #[test]
    fn manifest_accepts_both_spellings() {
        let m = module_parse_manifest(
            r#"{"sourceName":"A","version":"1.0","scriptUrl":"https://x/a.js","type":"anime","baseUrl":"https://x/","softsub":true}"#.into(),
        )
        .unwrap();
        assert_eq!(
            (m.source_name.as_str(), m.script_url.as_str(), m.softsub),
            ("A", "https://x/a.js", Some(true))
        );
        let luna = module_parse_manifest(
            r#"{"sourceName":"L","version":"2","scriptURL":"https://x/l.js","iconURL":"https://x/i.png","type":"manga"}"#.into(),
        )
        .unwrap();
        assert_eq!(
            (
                luna.script_url.as_str(),
                luna.icon_url.as_deref(),
                luna.base_url
            ),
            ("https://x/l.js", Some("https://x/i.png"), None)
        );
        assert!(matches!(
            module_parse_manifest("{}".into()),
            Err(ModuleError::BadManifest { .. })
        ));
    }

    #[test]
    fn async_functions_settle_through_await_and_timers() {
        let r = runner(
            "function wait(ms) { return new Promise(function (r) { setTimeout(r, ms); }); }
             async function searchResults(k) {
                 await wait(20);
                 await Promise.resolve();
                 return JSON.stringify([{ title: k.toUpperCase(), image: 'i', href: '/a' }, { title: 'no href' }]);
             }",
        );
        assert_eq!(
            r.search("frieren".into()).unwrap(),
            vec![SearchItem {
                title: "FRIEREN".into(),
                image: "i".into(),
                href: "/a".into()
            }]
        );
    }

    #[test]
    fn sync_functions_and_object_answers_work() {
        let r = runner(
            "function extractEpisodes(u) { return [{ number: 1, href: u + '/1' }, { number: '2', href: u + '/2', title: 'Two' }]; }",
        );
        let eps = r.episodes("https://s/show".into()).unwrap();
        assert_eq!(
            eps[0],
            EpisodeLink {
                number: 1.0,
                href: "https://s/show/1".into(),
                title: None
            }
        );
        assert_eq!(
            (eps[1].number, eps[1].title.as_deref()),
            (0.0, Some("Two")),
            "a non-number number is 0, like Swift"
        );
    }

    #[test]
    fn errors_and_missing_functions_are_reported() {
        let r = runner(
            "async function searchResults(k) { throw new Error('site changed'); } console.log('loaded', {a: 1});",
        );
        match r.search("x".into()) {
            Err(ModuleError::Script { detail }) => {
                assert!(detail.contains("site changed"), "{detail}")
            }
            other => panic!("expected a script error, got {other:?}"),
        }
        assert_eq!(
            r.streams("u".into()),
            Err(ModuleError::MissingFunction {
                name: "extractStreamUrl".into()
            })
        );
        assert_eq!(r.take_logs(), vec!["[log] loaded {\"a\":1}"]);
        assert!(r.take_logs().is_empty(), "logs are taken once");
    }

    #[test]
    fn a_promise_that_never_settles_fails_instead_of_hanging() {
        let r = runner("function searchResults() { return new Promise(function () {}); }");
        assert!(matches!(
            r.search("x".into()),
            Err(ModuleError::Script { .. })
        ));
    }

    struct FakeWeb;
    impl WebFetcher for FakeWeb {
        fn fetch(&self, url: String, options: String) -> String {
            std::thread::sleep(Duration::from_millis(200));
            let options: Json = serde_json::from_str(&options).unwrap();
            json!({ "success": true, "url": url, "requests": [url, options.to_string()],
                "cutoffUrl": options["cutoff"] })
            .to_string()
        }
    }

    #[test]
    fn network_fetch_loads_pages_side_by_side() {
        let script = r#"
            async function searchResults(k) {
                const [a, b] = await Promise.all([
                    networkFetch('https://a/', 7, { Referer: 'r' }, '.m3u8'),
                    networkFetchWithClicks('https://b/', '.play', { returnHTML: true })
                ]);
                const first = JSON.parse(a.requests[1]), second = JSON.parse(b.requests[1]);
                return JSON.stringify([
                    { title: a.cutoffUrl + a.cutoffTriggered + a.totalRequests, image: '' + first.timeoutSeconds, href: first.headers.Referer },
                    { title: '' + b.cutoffTriggered, image: second.clickSelectors[0] + second.timeoutSeconds, href: '' + second.returnHTML }
                ]);
            }"#;
        let r = ModuleRunner::new(script.into(), Some(Arc::new(FakeWeb))).unwrap();
        let started = Instant::now();
        let got = r.search("x".into()).unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(390),
            "one after the other"
        );
        assert_eq!(
            (
                got[0].title.as_str(),
                got[0].image.as_str(),
                got[0].href.as_str()
            ),
            (".m3u8true2", "7", "r")
        );
        assert_eq!(
            (
                got[1].title.as_str(),
                got[1].image.as_str(),
                got[1].href.as_str()
            ),
            ("false", ".play10", "true")
        );
        assert!(matches!(runner(script).search("x".into()),
            Err(ModuleError::Script { detail }) if detail.contains("not available")));
    }

    /// A site that takes 300 ms to answer, whatever the address.
    fn slow_site() -> u16 {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                std::thread::spawn(move || {
                    let mut stream = stream.unwrap();
                    let _ = stream.read(&mut [0; 1024]);
                    std::thread::sleep(Duration::from_millis(300));
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    );
                });
            }
        });
        port
    }

    #[test]
    fn requests_run_side_by_side() {
        let port = slow_site();
        let r = runner(
            r#"
            async function searchResults(site) {
                const texts = await Promise.all([1, 2, 3, 4].map(async n => (await fetchv2(site + n)).text()));
                return JSON.stringify([{ title: texts.join(), image: '', href: 'x' }]);
            }
            async function extractEpisodes(site) {
                const won = await Promise.race([
                    fetchv2(site).then(() => 9),
                    new Promise(done => setTimeout(done, 50, 1))
                ]);
                return JSON.stringify([{ number: won, href: 'x' }]);
            }"#,
        );
        let site = format!("http://127.0.0.1:{port}/");
        let started = Instant::now();
        assert_eq!(r.search(site.clone()).unwrap()[0].title, "ok,ok,ok,ok");
        assert!(
            started.elapsed() < Duration::from_millis(900),
            "one after the other"
        );
        // A module's own limit on a slow site works.
        assert_eq!(r.episodes(site.clone()).unwrap()[0].number, 1.0);
        // What was left behind doesn't disturb the next call.
        assert_eq!(r.search(site).unwrap()[0].title, "ok,ok,ok,ok");
    }

    /// A site that wants a check unless the request has the pass and the browser it was given to.
    /// "/hop" redirects to the same server under its other name.
    fn walled_site() -> u16 {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut request = Vec::new();
                let mut chunk = [0; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(n) if n > 0 => request.extend_from_slice(&chunk[..n]),
                        _ => break,
                    }
                }
                let request = String::from_utf8_lossy(&request).to_lowercase();
                let (head, body) = if request.starts_with("get /hop") {
                    (
                        format!("302 Found\r\nLocation: http://localhost:{port}/"),
                        "",
                    )
                } else if request.contains("cf_clearance=ok")
                    && request.contains("user-agent: browser")
                    && request.contains("mine=1")
                {
                    ("200 OK".to_string(), "in")
                } else {
                    (
                        "403 Forbidden\r\ncf-mitigated: challenge".to_string(),
                        "wait",
                    )
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        port
    }

    #[test]
    fn a_check_the_user_passed_lets_the_module_through() {
        let port = walled_site();
        let r = runner(
            r#"async function searchResults(url) {
                const page = await fetchv2(url, { 'user-agent': 'module', Cookie: 'mine=1' });
                return JSON.stringify([{ title: page.text(), image: '', href: '' + page.status }]);
            }"#,
        );
        let ask = |path: &str| {
            r.search(format!("http://127.0.0.1:{port}{path}")).unwrap()[0]
                .title
                .clone()
        };
        assert_eq!(ask("/hop"), "wait");
        assert_eq!(r.take_wall(), Some(format!("http://localhost:{port}/")));
        assert_eq!(r.take_wall(), None);

        module_set_clearance(
            "localhost".into(),
            "cf_clearance=ok".into(),
            "Browser".into(),
        );
        assert_eq!(ask("/hop"), "in");
        assert_eq!(r.take_wall(), None);

        // A pass the site no longer takes is dropped and asked for again, without looping.
        module_set_clearance(
            "localhost".into(),
            "cf_clearance=old".into(),
            "Browser".into(),
        );
        assert_eq!(ask("/hop"), "wait");
        assert!(r.take_wall().is_some());
        assert!(!clearances().contains_key("localhost"));
    }

    #[test]
    fn a_broken_script_still_loads() {
        let r = runner("function extractEpisodes() { return '[]'; }\nthis is not javascript");
        assert!(r.take_logs()[0].starts_with("[error] script load"));
    }

    #[test]
    fn prelude_helpers_match_the_swift_app() {
        let r = runner(
            "function searchResults() {
                return JSON.stringify([{ title: [btoa('hé'), atob(btoa('hé')), _0xB4F2().length, typeof soraFetch, typeof fetch,
                    getAttribute('<a href=\"/x\">', 'href'), getInnerText('<b> hi </b>')].join('|'), image: '', href: '' }]);
             }",
        );
        assert_eq!(
            r.search(String::new()).unwrap()[0].title,
            "aMOp|hé|16|function|function|/x|hi"
        );
    }

    #[test]
    fn stream_answers_in_every_shape() {
        assert_eq!(
            parse_streams(" https://cdn/x.m3u8 ").unwrap()[0].url,
            "https://cdn/x.m3u8"
        );
        let s = parse_streams(
            r#"{"streams":[{"title":"HD","streamUrl":"https://a/1.m3u8","headers":{"Referer":"https://a/","n":1}},
                {"url":"https://a/1.m3u8"},"https://a/2.m3u8","not a url"],
                "subtitles":"https://a/en.vtt","allSubtitles":[{"label":"English","file":"https://a/en.vtt"},{"src":"https://a/en.vtt"}]}"#,
        )
        .unwrap();
        assert_eq!(s.len(), 2, "duplicates and non-URLs dropped");
        assert_eq!(s[0].title.as_deref(), Some("HD"));
        assert_eq!(
            s[0].headers,
            HashMap::from([("Referer".to_string(), "https://a/".to_string())])
        );
        assert_eq!(s[1].subtitle.as_deref(), Some("https://a/en.vtt"));
        assert_eq!(s[1].subtitles.len(), 1);
        assert_eq!(s[1].subtitles[0].title.as_deref(), Some("English"));
        let single = parse_streams(
            r#"{"stream":{"url":"https://b/s.mp4","headers":{"Origin":"https://b"}}}"#,
        )
        .unwrap();
        assert_eq!(single[0].headers["Origin"], "https://b");
        assert!(
            parse_streams(r#"{"stream":null,"subtitles":null}"#)
                .unwrap()
                .is_empty(),
            "AniZone's answer when it finds nothing"
        );
        assert!(parse_streams("garbage").is_err());
    }

    #[test]
    fn manga_answers_in_every_shape() {
        let r = runner(
            "function searchResults(k) { return [{ id: '/m', title: k, imageURL: 'i' }, { href: '/n', title: 'N' }, { id: '', title: 'none' }]; }
             function extractDetails(u) { return { description: 'D', tags: ['a', 1] }; }
             function extractChapters(u) { return { fr: [], en: [
                 ['Extra', [{ id: '/x', chapter: NaN }]],
                 ['NaN', [{ id: '/y', chapter: NaN, scanlation_group: 'Named' }]],
                 ['10', [{ id: '/10', chapter: 10, title: 'Ten' }, { id: '/10b', chapter: 10 }]],
                 ['2.5', [{ id: '/2', title: '' }]],
                 [0, [{ id: '/0', chapter: 0 }]],
                 ['3', []]] }; }
             function extractImages(u) { return ['https://cdn/1.jpg', '', { url: 'https://cdn/2.jpg', headers: { referer: 'https://own/' } }]; }",
        );
        let found = r.manga_search("K".into()).unwrap();
        assert_eq!(
            found.iter().map(|i| i.href.as_str()).collect::<Vec<_>>(),
            ["/m", "/n"]
        );
        assert_eq!(found[0].image, "i");
        let details = r.manga_details("/m".into()).unwrap();
        assert_eq!((details.description.as_str(), details.tags.len()), ("D", 1));
        let chapters = r.chapters("/m".into()).unwrap();
        assert_eq!(
            chapters.iter().map(|c| c.href.as_str()).collect::<Vec<_>>(),
            ["/0", "/2", "/10", "/x", "/y"],
            "oldest first, specials after"
        );
        assert_eq!(chapters[1].number, Some(2.5));
        assert_eq!(chapters[4].title.as_deref(), Some("Named"));
        let pages = r
            .pages("/0".into(), "https://site.test/m/1".into())
            .unwrap();
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0].headers["Referer"], "https://site.test/");
        assert_eq!(pages[1].headers["referer"], "https://own/");
        assert!(!pages[1].headers.contains_key("Referer"));
    }

    /// Search, episodes and streams with real modules against their live sites (from the copies in
    /// ../movie-tv-anime-modules): `cargo test live_flow -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_flow() {
        let dir = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../movie-tv-anime-modules/modules"
        );
        let jobs: Vec<_> = ["animex", "anikuro", "allmanga", "anikoto", "anify"]
            .map(|name| {
                std::thread::spawn(move || {
                    let r = ModuleRunner::new(
                        std::fs::read_to_string(format!("{dir}/{name}/{name}.js")).unwrap(),
                        None,
                    )
                    .unwrap();
                    let outcome = (|| {
                        let show = r
                            .search("Naruto".into())?
                            .into_iter()
                            .find(|s| !s.href.is_empty())
                            .ok_or(ModuleError::TimedOut)?;
                        let episodes = r.episodes(show.href.clone())?;
                        let first = episodes.first().ok_or(ModuleError::BadResult {
                            detail: "no episodes".into(),
                        })?;
                        r.take_logs();
                        let streams = r.streams(first.href.clone())?;
                        let logs = if streams.is_empty() {
                            r.take_logs().join(" | ")
                        } else {
                            String::new()
                        };
                        Ok::<_, ModuleError>(format!(
                            "{} eps ({}), {} streams, first {:?} {logs}",
                            episodes.len(),
                            first.href,
                            streams.len(),
                            streams.first().map(|s| (&s.url, &s.headers))
                        ))
                    })();
                    format!(
                        "FLOW {name}: {}",
                        outcome.unwrap_or_else(|e| format!("ERROR {e}"))
                    )
                })
            })
            .into();
        for job in jobs {
            println!("{}", job.join().unwrap());
        }
    }

    /// Searches with every local module and prints what each finds, to see which work on QuickJS:
    /// `cargo test survey -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn survey_local_modules() {
        let dir = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../movie-tv-anime-modules/modules"
        );
        let mut jobs = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            for file in std::fs::read_dir(entry.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                let path = file.path();
                let Some(manifest) = std::fs::read_to_string(&path)
                    .ok()
                    .filter(|_| path.extension().is_some_and(|e| e == "json"))
                    .and_then(|j| module_parse_manifest(j).ok())
                else {
                    continue;
                };
                if manifest.media_type != "anime" {
                    continue;
                }
                let script = path.with_extension("js");
                jobs.push(std::thread::spawn(move || {
                    let name = path.file_stem().unwrap().to_string_lossy().to_string();
                    let Ok(source) = std::fs::read_to_string(&script) else {
                        return format!("{name}: no script");
                    };
                    let runner = match ModuleRunner::new(source, None) {
                        Ok(r) => r,
                        Err(e) => return format!("{name}: {e}"),
                    };
                    match runner.search("Naruto".into()) {
                        Ok(items) => {
                            let real: Vec<_> = items
                                .iter()
                                .filter(|i| !i.href.is_empty() && i.title != "Error")
                                .collect();
                            let first = real
                                .first()
                                .map(|i| format!("{} -> {}", i.title, i.href))
                                .unwrap_or_default();
                            format!("{name}: {} results {first}", real.len())
                        }
                        Err(e) => format!(
                            "{name}: ERROR {}",
                            e.to_string().lines().next().unwrap_or_default()
                        ),
                    }
                }));
            }
        }
        for job in jobs {
            println!("SURVEY {}", job.join().unwrap());
        }
    }
}
