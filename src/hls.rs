//! HLS playlist parsing for downloads: variant choice, media-playlist plans, local playlists and
//! AES-128 segment decryption. Ported from Shirox/Services/HLSManifestParser.swift.

use std::collections::{HashMap, HashSet};

use aes::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use url::Url;

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct HlsByteRange {
    pub length: u64,
    pub offset: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, uniffi::Enum)]
pub enum HlsKeyMethod {
    Aes128,
    SampleAes,
}

/// Encryption applied to a segment. A missing key means cleartext.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct HlsKey {
    pub method: HlsKeyMethod,
    pub url: Option<String>,
    /// Explicit IV from the tag. When absent, use `hls_default_iv(media_sequence)`.
    pub iv: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct HlsPlannedSegment {
    pub url: String,
    pub duration: f64,
    pub byte_range: Option<HlsByteRange>,
    pub key: Option<HlsKey>,
    pub media_sequence: u64,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct HlsInitSegment {
    pub url: String,
    pub byte_range: Option<HlsByteRange>,
    pub key: Option<HlsKey>,
}

/// One language of a stream's separate audio (`#EXT-X-MEDIA:TYPE=AUDIO` with a URI).
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct HlsAudioRendition {
    pub url: String,
    /// The playlist's NAME; none when it gave none, so the app can show its own localized label.
    pub name: Option<String>,
    pub language: Option<String>,
    pub is_default: bool,
}

/// The variant taken from a master playlist, and the audio renditions it plays with.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct HlsVariantChoice {
    pub video: String,
    /// Every rendition of the variant's audio group, in the playlist's order.
    pub audio_renditions: Vec<HlsAudioRendition>,
    pub bandwidth: u64,
    pub codecs: Option<String>,
}

/// A downloaded audio rendition, as the local master playlist names it.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct HlsLocalAudio {
    pub playlist: String,
    pub name: String,
    pub language: Option<String>,
    pub is_default: bool,
}

/// Everything needed to download one media playlist offline.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct HlsDownloadPlan {
    /// Present for fMP4/CMAF streams (`#EXT-X-MAP`).
    pub init_segment: Option<HlsInitSegment>,
    pub segments: Vec<HlsPlannedSegment>,
}

fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.split(['\n', '\r']).map(str::trim)
}

fn resolve(uri: &str, base: &Url) -> Option<String> {
    base.join(uri).ok().map(String::from)
}

/// Parse an HLS attribute list (`KEY=VALUE,KEY="quoted,value"`), dropping quotes and keeping
/// commas inside quoted values.
fn parse_attributes(s: &str) -> HashMap<String, String> {
    let mut result = HashMap::new();
    let (mut key, mut value) = (String::new(), String::new());
    let (mut reading_key, mut in_quotes) = (true, false);
    for ch in s.chars() {
        if reading_key {
            if ch == '=' {
                reading_key = false;
                value.clear();
            } else {
                key.push(ch);
            }
        } else if ch == '"' {
            in_quotes = !in_quotes;
        } else if ch == ',' && !in_quotes {
            result.insert(key.trim().to_string(), std::mem::take(&mut value));
            key.clear();
            reading_key = true;
        } else {
            value.push(ch);
        }
    }
    if !key.is_empty() {
        result.insert(key.trim().to_string(), value);
    }
    result
}

struct Variant {
    url: String,
    bandwidth: u64,
    attrs: HashMap<String, String>,
}

impl Variant {
    fn height(&self) -> Option<u64> {
        self.attrs
            .get("RESOLUTION")?
            .split('x')
            .next_back()?
            .parse()
            .ok()
    }
}

/// The variant to take from a master playlist. `quality` is "highest", "lowest" or a height such
/// as "720": a height takes that rung, else the best one below it, else the smallest (the rule the
/// player's Preferred Quality uses). Returns none for a media playlist.
#[uniffi::export]
pub fn hls_select_variant(
    manifest: String,
    base_url: String,
    quality: String,
) -> Option<HlsVariantChoice> {
    let base = Url::parse(&base_url).ok()?;
    let lines: Vec<&str> = lines(&manifest).collect();
    let mut variants = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") else {
            continue;
        };
        let attrs = parse_attributes(rest);
        let bandwidth = attrs
            .get("BANDWIDTH")
            .and_then(|b| b.parse().ok())
            .unwrap_or(0);
        let Some(uri) = lines[i + 1..]
            .iter()
            .find(|l| !l.is_empty() && !l.starts_with('#'))
        else {
            continue;
        };
        let Some(url) = resolve(uri, &base) else {
            continue;
        };
        variants.push(Variant {
            url,
            bandwidth,
            attrs,
        });
    }

    // Ties keep the first variant, like the Swift original: max_by_key alone would keep the last.
    let highest = variants.iter().rev().max_by_key(|v| v.bandwidth);
    let picked = match quality.as_str() {
        "lowest" => variants.iter().min_by_key(|v| v.bandwidth),
        "highest" => highest,
        q => match q.parse::<u64>() {
            Err(_) => highest,
            Ok(target) => {
                let measured: Vec<(&Variant, u64)> = variants
                    .iter()
                    .filter_map(|v| Some((v, v.height()?)))
                    .collect();
                if measured.is_empty() {
                    highest
                } else if let Some(top) =
                    measured.iter().map(|m| m.1).filter(|h| *h <= target).max()
                {
                    measured
                        .iter()
                        .filter(|m| m.1 == top)
                        .rev()
                        .max_by_key(|m| m.0.bandwidth)
                        .map(|m| m.0)
                } else {
                    measured.iter().min_by_key(|m| m.1).map(|m| m.0)
                }
            }
        },
    }?;

    let mut audio_renditions = Vec::new();
    if let Some(group) = picked.attrs.get("AUDIO") {
        let mut seen = HashSet::new();
        for line in &lines {
            let Some(rest) = line.strip_prefix("#EXT-X-MEDIA:") else {
                continue;
            };
            let attrs = parse_attributes(rest);
            if attrs.get("TYPE").map(String::as_str) != Some("AUDIO")
                || attrs.get("GROUP-ID") != Some(group)
            {
                continue;
            }
            let Some(url) = attrs.get("URI").and_then(|u| resolve(u, &base)) else {
                continue;
            };
            if !seen.insert(url.clone()) {
                continue;
            }
            audio_renditions.push(HlsAudioRendition {
                url,
                name: attrs.get("NAME").cloned(),
                language: attrs.get("LANGUAGE").cloned(),
                is_default: attrs.get("DEFAULT").map(String::as_str) == Some("YES"),
            });
        }
    }
    Some(HlsVariantChoice {
        video: picked.url.clone(),
        audio_renditions,
        bandwidth: picked.bandwidth,
        codecs: picked.attrs.get("CODECS").cloned(),
    })
}

/// The rendition played by default: the group's DEFAULT=YES one, else its first.
#[uniffi::export]
pub fn hls_default_audio(choice: &HlsVariantChoice) -> Option<String> {
    let renditions = &choice.audio_renditions;
    renditions
        .iter()
        .find(|r| r.is_default)
        .or(renditions.first())
        .map(|r| r.url.clone())
}

fn parse_key(attr_string: &str, base: &Url) -> Option<HlsKey> {
    let attrs = parse_attributes(attr_string);
    let method = match attrs.get("METHOD")?.as_str() {
        "AES-128" => HlsKeyMethod::Aes128,
        "SAMPLE-AES" => HlsKeyMethod::SampleAes,
        _ => return None, // NONE (cleartext from here on) or a method we can't handle
    };
    Some(HlsKey {
        method,
        url: attrs.get("URI").and_then(|u| resolve(u, base)),
        iv: attrs.get("IV").and_then(|iv| parse_hex_iv(iv)),
    })
}

/// A `0x…` (or bare hex) IV as 16 bytes, or none when it isn't 16 bytes.
fn parse_hex_iv(raw: &str) -> Option<Vec<u8>> {
    let lower = raw.to_ascii_lowercase();
    let hex = lower.strip_prefix("0x").unwrap_or(&lower);
    if hex.len() != 32 || !hex.is_ascii() {
        return None;
    }
    (0..32)
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect()
}

fn parse_byte_range(spec: &str) -> Option<(u64, Option<u64>)> {
    let mut parts = spec.splitn(2, '@');
    let length = parts.next()?.parse().ok()?;
    Some((length, parts.next().map(|o| o.parse().unwrap_or(0))))
}

/// Parse a media playlist into a download plan: the fMP4 init segment (`#EXT-X-MAP`), per-segment
/// encryption (`#EXT-X-KEY`) and byte ranges (`#EXT-X-BYTERANGE`).
#[uniffi::export]
pub fn hls_parse_media_playlist(text: String, base_url: String) -> HlsDownloadPlan {
    let mut plan = HlsDownloadPlan {
        init_segment: None,
        segments: Vec::new(),
    };
    let Ok(base) = Url::parse(&base_url) else {
        return plan;
    };

    let mut current_key: Option<HlsKey> = None;
    let mut media_sequence = 0u64;
    let mut pending_duration = 0.0;
    let mut pending_range: Option<(u64, Option<u64>)> = None;
    // An absent offset means "right after the previous sub-range of the same URI".
    let mut last_range_end: HashMap<String, u64> = HashMap::new();

    for line in lines(&text).filter(|l| !l.is_empty()) {
        if let Some(v) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            media_sequence = v.parse().unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("#EXT-X-KEY:") {
            current_key = parse_key(v, &base);
        } else if let Some(v) = line.strip_prefix("#EXT-X-MAP:") {
            let attrs = parse_attributes(v);
            if let Some(url) = attrs.get("URI").and_then(|u| resolve(u, &base)) {
                let byte_range = attrs
                    .get("BYTERANGE")
                    .and_then(|r| parse_byte_range(r))
                    .map(|(length, offset)| HlsByteRange {
                        length,
                        offset: offset.unwrap_or(0),
                    });
                plan.init_segment = Some(HlsInitSegment {
                    url,
                    byte_range,
                    key: current_key.clone(),
                });
            }
        } else if let Some(v) = line.strip_prefix("#EXTINF:") {
            pending_duration = v
                .split(',')
                .next()
                .and_then(|d| d.trim().parse().ok())
                .unwrap_or(0.0);
        } else if let Some(v) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            pending_range = Some(parse_byte_range(v).unwrap_or((0, None)));
        } else if line.starts_with('#') {
            continue; // a tag downloads don't need
        } else if let Some(url) = resolve(line, &base) {
            let byte_range = pending_range.take().map(|(length, offset)| {
                let offset =
                    offset.unwrap_or_else(|| last_range_end.get(&url).copied().unwrap_or(0));
                last_range_end.insert(url.clone(), offset + length);
                HlsByteRange { length, offset }
            });
            plan.segments.push(HlsPlannedSegment {
                url,
                duration: pending_duration,
                byte_range,
                key: current_key.clone(),
                media_sequence,
            });
            media_sequence += 1;
        }
    }
    plan
}

/// A self-contained local media playlist for downloaded, decrypted segments named
/// `<prefix><i>.<extension>`, with `#EXT-X-MAP` for an fMP4 init file. Never emits `#EXT-X-KEY`.
#[uniffi::export]
pub fn hls_local_manifest(
    durations: Vec<f64>,
    segment_extension: String,
    init_file_name: Option<String>,
    segment_prefix: String,
) -> String {
    let longest = durations
        .iter()
        .copied()
        .fold(None, |m: Option<f64>, d| Some(m.map_or(d, |m| m.max(d))));
    let target = (longest.unwrap_or(10.0).ceil() as i64).max(1);
    let version = if init_file_name.is_some() { 7 } else { 3 };
    let mut m = format!(
        "#EXTM3U\n#EXT-X-VERSION:{version}\n#EXT-X-TARGETDURATION:{target}\n#EXT-X-MEDIA-SEQUENCE:0\n"
    );
    if let Some(init) = init_file_name {
        m += &format!("#EXT-X-MAP:URI=\"{init}\"\n");
    }
    for (index, duration) in durations.iter().enumerate() {
        m += &format!("#EXTINF:{duration:?},\n{segment_prefix}{index}.{segment_extension}\n");
    }
    m + "#EXT-X-ENDLIST"
}

/// A quoted-string attribute can't hold a quote or a line break.
fn quoted(value: &str) -> String {
    value.replace('"', "'").replace(['\r', '\n'], " ")
}

/// The local master playlist for a download whose audio came separately: one variant, and each
/// downloaded audio rendition under its own name. Exactly one is the default: the source's, else
/// the first.
#[uniffi::export]
pub fn hls_local_multivariant_manifest(
    video_playlist: String,
    audio: Vec<HlsLocalAudio>,
    bandwidth: u64,
    codecs: Option<String>,
) -> String {
    let mut inf = format!(
        "#EXT-X-STREAM-INF:BANDWIDTH={},AUDIO=\"audio\"",
        bandwidth.max(1)
    );
    if let Some(codecs) = codecs {
        inf += &format!(",CODECS=\"{codecs}\"");
    }
    let default_index = audio.iter().position(|a| a.is_default).unwrap_or(0);
    let mut out = vec![
        "#EXTM3U".to_string(),
        "#EXT-X-VERSION:7".into(),
        "#EXT-X-INDEPENDENT-SEGMENTS".into(),
    ];
    for (index, rendition) in audio.iter().enumerate() {
        let mut line = format!(
            "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"{}\"",
            quoted(&rendition.name)
        );
        if let Some(language) = &rendition.language {
            line += &format!(",LANGUAGE=\"{}\"", quoted(language));
        }
        line += if index == default_index {
            ",DEFAULT=YES,AUTOSELECT=YES"
        } else {
            ",DEFAULT=NO,AUTOSELECT=YES"
        };
        out.push(format!("{line},URI=\"{}\"", rendition.playlist));
    }
    out.push(inf);
    out.push(video_playlist);
    out.join("\n")
}

/// The 16-byte big-endian IV HLS derives from a media sequence number when `#EXT-X-KEY` has none.
#[uniffi::export]
pub fn hls_default_iv(media_sequence: u64) -> Vec<u8> {
    let mut iv = vec![0u8; 16];
    iv[8..].copy_from_slice(&media_sequence.to_be_bytes());
    iv
}

/// AES-128-CBC decrypt with PKCS7 padding (HLS `METHOD=AES-128`). None on a bad key, IV or padding.
#[uniffi::export]
pub fn hls_decrypt_aes128_cbc(data: Vec<u8>, key: Vec<u8>, iv: Vec<u8>) -> Option<Vec<u8>> {
    if data.is_empty() {
        return None;
    }
    let cipher = cbc::Decryptor::<aes::Aes128>::new_from_slices(&key, &iv).ok()?;
    cipher.decrypt_padded_vec_mut::<Pkcs7>(&data).ok()
}

/// AES-128-CBC encrypt with PKCS7 padding: the inverse of `hls_decrypt_aes128_cbc`.
#[uniffi::export]
pub fn hls_encrypt_aes128_cbc(data: Vec<u8>, key: Vec<u8>, iv: Vec<u8>) -> Option<Vec<u8>> {
    if data.is_empty() {
        return None;
    }
    let cipher = cbc::Encryptor::<aes::Aes128>::new_from_slices(&key, &iv).ok()?;
    Some(cipher.encrypt_padded_vec_mut::<Pkcs7>(&data))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "https://cdn.example/video/index.m3u8";

    fn plan(m: &str) -> HlsDownloadPlan {
        hls_parse_media_playlist(m.into(), BASE.into())
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn plain_ts_media_playlist_parses_segments_and_durations() {
        let p = plan(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:10\n#EXT-X-MEDIA-SEQUENCE:0\n\
             #EXTINF:9.009,\nhttps://cdn.example/video/seg0.ts\n#EXTINF:9.009,\nseg1.ts\n#EXT-X-ENDLIST",
        );
        assert!(p.init_segment.is_none());
        assert_eq!(
            p.segments.iter().map(|s| s.duration).collect::<Vec<_>>(),
            vec![9.009, 9.009]
        );
        assert_eq!(p.segments[0].url, "https://cdn.example/video/seg0.ts");
        assert_eq!(p.segments[1].url, "https://cdn.example/video/seg1.ts");
        assert!(p.segments[0].key.is_none() && p.segments[0].byte_range.is_none());
    }

    #[test]
    fn crlf_line_endings_parse_the_same() {
        let p = plan("#EXTM3U\r\n#EXTINF:4.0,\r\nseg0.ts\r\n#EXT-X-ENDLIST\r\n");
        assert_eq!(p.segments.len(), 1);
        assert_eq!(p.segments[0].duration, 4.0);
    }

    #[test]
    fn fmp4_playlist_captures_init_segment() {
        let p = plan(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:6.000,\nseg0.m4s\n#EXTINF:6.000,\nseg1.m4s\n#EXT-X-ENDLIST",
        );
        assert_eq!(
            p.init_segment.unwrap().url,
            "https://cdn.example/video/init.mp4"
        );
        assert_eq!(p.segments[1].url, "https://cdn.example/video/seg1.m4s");
    }

    #[test]
    fn aes128_key_applies_to_following_segments_with_explicit_iv() {
        let p = plan(
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"https://k.example/key.bin\",IV=0x00000000000000000000000000000001\n\
             #EXTINF:10.0,\nseg0.ts\n#EXTINF:10.0,\nseg1.ts\n#EXT-X-ENDLIST",
        );
        for seg in &p.segments {
            let key = seg.key.as_ref().unwrap();
            assert_eq!(key.method, HlsKeyMethod::Aes128);
            assert_eq!(key.url.as_deref(), Some("https://k.example/key.bin"));
        }
        let mut expected = vec![0u8; 16];
        expected[15] = 1;
        assert_eq!(p.segments[0].key.as_ref().unwrap().iv, Some(expected));
    }

    #[test]
    fn aes128_without_iv_derives_from_media_sequence() {
        let p = plan(
            "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:5\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:10.0,\nseg0.ts",
        );
        assert!(p.segments[0].key.as_ref().unwrap().iv.is_none());
        assert_eq!(p.segments[0].media_sequence, 5);
        let mut expected = vec![0u8; 16];
        expected[15] = 5;
        assert_eq!(hls_default_iv(5), expected);
        assert_eq!(hls_default_iv(0x0102)[14..], [1, 2]);
    }

    #[test]
    fn key_method_none_clears_encryption() {
        let p = plan(
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:10,\na.ts\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:10,\nb.ts",
        );
        assert_eq!(
            p.segments[0].key.as_ref().unwrap().method,
            HlsKeyMethod::Aes128
        );
        assert!(p.segments[1].key.is_none());
    }

    #[test]
    fn byte_range_continuation_offset() {
        let p = plan(
            "#EXTM3U\n#EXTINF:10.0,\n#EXT-X-BYTERANGE:75232@0\nmain.ts\n#EXTINF:10.0,\n#EXT-X-BYTERANGE:82112\nmain.ts",
        );
        assert_eq!(
            p.segments[0].byte_range,
            Some(HlsByteRange {
                length: 75232,
                offset: 0
            })
        );
        assert_eq!(
            p.segments[1].byte_range,
            Some(HlsByteRange {
                length: 82112,
                offset: 75232
            })
        );
    }

    const LADDER: &str = "#EXTM3U\n\
        #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=854x480\n480.m3u8\n\
        #EXT-X-STREAM-INF:BANDWIDTH=2800000,RESOLUTION=1280x720\n720.m3u8\n\
        #EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080\n1080.m3u8";

    fn pick(q: &str) -> Option<String> {
        hls_select_variant(
            LADDER.into(),
            "https://cdn.example/master.m3u8".into(),
            q.into(),
        )
        .map(|c| c.video.rsplit('/').next().unwrap().to_string())
    }

    #[test]
    fn variant_quality_picks_the_rung() {
        assert_eq!(pick("highest").as_deref(), Some("1080.m3u8"));
        assert_eq!(pick("720").as_deref(), Some("720.m3u8"));
        assert_eq!(pick("lowest").as_deref(), Some("480.m3u8"));
        assert_eq!(
            pick("900").as_deref(),
            Some("720.m3u8"),
            "no 900p rung: the best one below it"
        );
        assert_eq!(
            pick("360").as_deref(),
            Some("480.m3u8"),
            "all above 360p: the smallest"
        );
        assert_eq!(
            pick("auto").as_deref(),
            Some("1080.m3u8"),
            "an unknown setting takes the highest"
        );
    }

    #[test]
    fn equal_bandwidth_keeps_the_first_variant() {
        let m =
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\na.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=1\nb.m3u8";
        let c = hls_select_variant(m.into(), BASE.into(), "highest".into()).unwrap();
        assert_eq!(c.video, "https://cdn.example/video/a.m3u8");
    }

    #[test]
    fn select_variant_is_none_for_media_playlist() {
        assert!(
            hls_select_variant(
                "#EXTM3U\n#EXTINF:10.0,\nseg0.ts".into(),
                BASE.into(),
                "highest".into()
            )
            .is_none()
        );
    }

    #[test]
    fn variant_carries_its_audio_group() {
        let m = "#EXTM3U\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Japanese\",LANGUAGE=\"ja\",URI=\"ja.m3u8\"\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English, dub\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"en.m3u8\"\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"other\",NAME=\"X\",URI=\"x.m3u8\"\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Muxed\"\n\
            #EXT-X-STREAM-INF:BANDWIDTH=900,AUDIO=\"aud\",CODECS=\"avc1.64001f,mp4a.40.2\"\nv.m3u8";
        let c = hls_select_variant(m.into(), BASE.into(), "highest".into()).unwrap();
        assert_eq!(
            c.audio_renditions.len(),
            2,
            "other groups and URI-less renditions are left out"
        );
        assert_eq!(c.audio_renditions[1].name.as_deref(), Some("English, dub"));
        assert_eq!(c.codecs.as_deref(), Some("avc1.64001f,mp4a.40.2"));
        assert_eq!(
            hls_default_audio(&c).as_deref(),
            Some("https://cdn.example/video/en.m3u8")
        );
    }

    #[test]
    fn local_manifest_ts_has_no_map_or_key() {
        let out = hls_local_manifest(vec![9.009, 9.009], "ts".into(), None, "seg_".into());
        assert!(out.contains("#EXT-X-VERSION:3") && out.contains("#EXT-X-TARGETDURATION:10"));
        assert!(
            out.contains("#EXTINF:9.009,\nseg_0.ts")
                && out.contains("seg_1.ts")
                && out.ends_with("#EXT-X-ENDLIST")
        );
        assert!(!out.contains("#EXT-X-MAP") && !out.contains("#EXT-X-KEY"));
    }

    #[test]
    fn local_manifest_fmp4_emits_map_and_version7() {
        let out = hls_local_manifest(
            vec![6.0, 6.0],
            "m4s".into(),
            Some("init.mp4".into()),
            "seg_".into(),
        );
        assert!(out.contains("#EXT-X-VERSION:7") && out.contains("#EXT-X-MAP:URI=\"init.mp4\""));
        assert!(out.contains("#EXTINF:6.0,\nseg_0.m4s") && out.contains("seg_1.m4s"));
    }

    #[test]
    fn local_multivariant_has_exactly_one_default() {
        let audio = vec![
            HlsLocalAudio {
                playlist: "a0.m3u8".into(),
                name: "Ja\"p\"".into(),
                language: Some("ja".into()),
                is_default: false,
            },
            HlsLocalAudio {
                playlist: "a1.m3u8".into(),
                name: "En".into(),
                language: None,
                is_default: false,
            },
        ];
        let out = hls_local_multivariant_manifest("video.m3u8".into(), audio, 0, None);
        assert_eq!(out.matches("DEFAULT=YES").count(), 1);
        assert!(
            out.contains("NAME=\"Ja'p'\",LANGUAGE=\"ja\",DEFAULT=YES"),
            "the first is the default when none is"
        );
        assert!(out.contains("BANDWIDTH=1,AUDIO=\"audio\"\nvideo.m3u8"));
    }

    #[test]
    fn decrypt_matches_openssl_vector_and_round_trips() {
        // openssl enc -aes-128-cbc -K 000102...0f -iv 101112...1f
        let key = hex("000102030405060708090a0b0c0d0e0f");
        let iv = hex("101112131415161718191a1b1c1d1e1f");
        let cipher = hex(
            "3f619c6faefed52c801aa3d5ffd7997860d9b12a37c6847cd0c17b79579ad0b2509aee17fe8ab6c6e5f5adec88d47bfd",
        );
        let plain = hls_decrypt_aes128_cbc(cipher.clone(), key.clone(), iv.clone()).unwrap();
        assert_eq!(
            String::from_utf8(plain.clone()).unwrap(),
            "The quick brown fox jumps over the lazy dog!!!"
        );
        assert_eq!(
            hls_encrypt_aes128_cbc(plain, key.clone(), iv.clone()),
            Some(cipher)
        );
        assert!(
            hls_decrypt_aes128_cbc(vec![1, 2, 3], key, iv).is_none(),
            "bad length must fail, not panic"
        );
    }
}
