//! X / Twitter status pages (port of yt-dlp `TwitterIE`).
//!
//! Anonymous path: the syndication API (`cdn.syndication.twimg.com/tweet-result`,
//! one request, same mp4/HLS variants as the logged-in API). When it has
//! nothing (tombstone for NSFW/age-restricted, deleted or limited tweets) we
//! fall back to GraphQL `TweetResultByRestId` with a guest token, which also
//! gives the precise reason (NSFW, protected, suspended...).

use crate::client::Client;
use crate::error::{Error, OrExtract, Result};
use crate::info::{Extracted, Format, Headers, Info, Playlist, Thumbnail};
use crate::utils::{Pick, unified_timestamp};
use regex_lite::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

const KEY: &str = "Twitter";
const AUTH: &str = "AAAAAAAAAAAAAAAAAAAAANRILgAAAAAAnNwIzUejRCOuH5E6I8xnZz4puTs%3D1Zv7ttfk8LF81IUq16cHjhLTvJu4FA33AGWWjCpTnA";
const GRAPHQL_ENDPOINT: &str = "https://x.com/i/api/graphql/2ICDjqPd81tulZcYrtpTuQ/TweetResultByRestId";

crate::extractor!(
    IE,
    "Twitter",
    r"^https?://(?:(?:www|m|mobile)\.)?(?:twitter|x|fixupx|fxtwitter|vxtwitter)\.com/(?:(?:i/web|[^/?#]+)/status(?:es)?|statuses)/(?P<id>\d+)",
    extract
);

static MEDIA_ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"_video/(\d+)/").unwrap());
static DIM_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/(\d+)x(\d+)/").unwrap());
static URL_JUNK_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+(https?://[^ ]+)").unwrap());
static HLS_AUDIO_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^audio-(\d{4,})").unwrap());

async fn extract(c: &Client, url: &str) -> Result<Extracted> {
    let twid = crate::extractor::match_url(&IE, url)
        .and_then(|m| m.name("id").map(|x| x.as_str().to_string()))
        .or_extract(KEY, "tweet id")?;

    let status = match syndication(c, &twid).await {
        Ok(Some(s)) => s,
        Ok(None) => graphql(c, &twid).await?,
        Err(e) => {
            c.debug(&format!("[{KEY}] syndication failed ({e}); trying GraphQL"));
            graphql(c, &twid).await?
        }
    };
    build(c, &twid, url, status).await
}

// ---------------------------------------------------------------- syndication

/// `((Number(twid) / 1e15) * Math.PI).toString(36).replace(/(0+|\.)/g, '')`
fn syndication_token(twid: &str) -> String {
    let n: f64 = twid.parse::<u64>().map(|v| v as f64).unwrap_or(0.0);
    js_number_to_radix36((n / 1e15) * std::f64::consts::PI).replace(['0', '.'], "")
}

/// Port of yt-dlp's `js_number_to_string(val, 36)` (V8's DoubleToRadixCString).
fn js_number_to_radix36(val: f64) -> String {
    const ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    const RADIX: f64 = 36.0;
    if !val.is_finite() {
        return "NaN".into();
    }
    if val == 0.0 {
        return "0".into();
    }
    let v = val.abs();
    let (mut fraction, mut integer) = (v.fract(), v.trunc());
    let ulp = f64::from_bits(v.to_bits() + 1) - v;
    let mut delta = f64::from_bits(1).max(ulp / 2.0);
    let mut frac_digits: Vec<u8> = Vec::new();
    let has_point = fraction >= delta;
    while fraction >= delta {
        delta *= RADIX;
        let t = fraction * RADIX;
        let digit = t.trunc();
        fraction = t.fract();
        frac_digits.push(digit as u8);
        let needs_rounding = fraction > 0.5 || (fraction == 0.5 && (digit as u64) & 1 == 1);
        if needs_rounding && fraction + delta > 1.0 {
            // propagate the carry through the fractional digits
            loop {
                match frac_digits.last_mut() {
                    Some(d) if f64::from(*d) + 1.0 < RADIX => {
                        *d += 1;
                        break;
                    }
                    Some(_) => {
                        frac_digits.pop();
                    }
                    None => {
                        integer += 1.0;
                        break;
                    }
                }
            }
            break;
        }
    }
    let mut int = integer as u128;
    let mut out = Vec::new();
    loop {
        out.push(ALPHABET[(int % 36) as usize]);
        int /= 36;
        if int == 0 {
            break;
        }
    }
    if val < 0.0 {
        out.push(b'-');
    }
    out.reverse();
    if has_point {
        out.push(b'.');
        out.extend(frac_digits.iter().map(|&d| ALPHABET[d as usize]));
    }
    String::from_utf8(out).unwrap_or_default()
}

/// `Ok(None)` when the endpoint has no usable tweet (tombstone / empty / 404).
async fn syndication(c: &Client, twid: &str) -> Result<Option<Value>> {
    let token = syndication_token(twid);
    c.debug(&format!("GET syndication tweet-result {twid}"));
    let resp = c
        .get("https://cdn.syndication.twimg.com/tweet-result")
        .query(&[("id", twid), ("token", token.as_str())])
        .header("User-Agent", "Googlebot")
        .send()
        .await?;
    if resp.status().as_u16() == 404 {
        return Ok(None);
    }
    if !resp.status().is_success() {
        return Err(Error::Status { status: resp.status().as_u16(), url: resp.url().to_string() });
    }
    let v: Value = serde_json::from_slice(&resp.bytes().await?)?;
    if v.get("__typename").and_then(Value::as_str) == Some("TweetTombstone") || v.get("id_str").is_none() {
        return Ok(None);
    }
    Ok(Some(syndication_to_legacy(v, twid)))
}

/// Reshape a syndication result like the legacy/GraphQL status.
fn syndication_to_legacy(mut s: Value, twid: &str) -> Value {
    fn media_of(s: &Value, twid: &str) -> Vec<Value> {
        s.arr_at("/mediaDetails")
            .iter()
            .filter(|d| d.is_object())
            .map(|d| {
                let mut d = d.clone();
                let id = d
                    .arr_at("/video_info/variants")
                    .iter()
                    .filter_map(|v| v.str_at("/url"))
                    .find_map(|u| MEDIA_ID_RE.captures(&u).map(|m| m[1].to_string()))
                    .unwrap_or_else(|| twid.to_string());
                d["id_str"] = Value::String(id);
                d
            })
            .collect()
    }
    let media = media_of(&s, twid);
    s["extended_entities"] = json!({ "media": media });
    if let Some(q) = s.get("quoted_tweet").filter(|q| q.is_object()).cloned() {
        let qm = media_of(&q, twid);
        s["quoted_status"] = json!({ "extended_entities": { "media": qm } });
    }
    // syndication has no reply_count; conversation_count is the same number
    if s.get("reply_count").is_none()
        && let Some(n) = s.get("conversation_count").cloned() {
            s["reply_count"] = n;
        }
    s
}

// -------------------------------------------------------------------- GraphQL

async fn graphql(c: &Client, twid: &str) -> Result<Value> {
    let auth = format!("Bearer {AUTH}");
    c.debug("POST api.x.com guest/activate.json");
    let gt: Value = c
        .json(c.post("https://api.x.com/1.1/guest/activate.json").header("Authorization", &auth).body(""))
        .await?;
    let guest = gt.str_at("/guest_token").ok_or_else(|| Error::extract(KEY, "could not retrieve guest token"))?;
    let variables = json!({"tweetId": twid, "withCommunity": false, "includePromotedContent": false, "withVoice": false});
    let mut features = serde_json::Map::new();
    for k in [
        "creator_subscriptions_tweet_preview_api_enabled",
        "tweetypie_unmention_optimization_enabled",
        "responsive_web_edit_tweet_api_enabled",
        "graphql_is_translatable_rweb_tweet_is_translatable_enabled",
        "view_counts_everywhere_api_enabled",
        "longform_notetweets_consumption_enabled",
        "freedom_of_speech_not_reach_fetch_enabled",
        "standardized_nudges_misinfo",
        "tweet_with_visibility_results_prefer_gql_limited_actions_policy_enabled",
        "longform_notetweets_rich_text_read_enabled",
        "longform_notetweets_inline_media_enabled",
        "responsive_web_graphql_exclude_directive_enabled",
        "responsive_web_graphql_timeline_navigation_enabled",
    ] {
        features.insert(k.into(), Value::Bool(true));
    }
    for k in [
        "responsive_web_twitter_article_tweet_consumption_enabled",
        "tweet_awards_web_tipping_enabled",
        "verified_phone_label_enabled",
        "responsive_web_media_download_video_enabled",
        "responsive_web_graphql_skip_user_profile_image_extensions_enabled",
        "responsive_web_enhance_cards_enabled",
    ] {
        features.insert(k.into(), Value::Bool(false));
    }
    let (variables, features) = (variables.to_string(), Value::Object(features).to_string());
    c.debug(&format!("GET GraphQL TweetResultByRestId {twid}"));
    let resp = c
        .get(GRAPHQL_ENDPOINT)
        .query(&[
            ("variables", variables.as_str()),
            ("features", features.as_str()),
            ("fieldToggles", r#"{"withArticleRichContentState":false}"#),
        ])
        .header("Authorization", &auth)
        .header("x-guest-token", guest)
        .send()
        .await?;
    let status = resp.status().as_u16();
    if !resp.status().is_success() && ![400, 401, 403, 404].contains(&status) {
        return Err(Error::Status { status, url: resp.url().to_string() });
    }
    let data: Value = serde_json::from_slice(&resp.bytes().await?)?;
    let errors: Vec<String> = data.arr_at("/errors").iter().filter_map(|e| e.str_at("/message")).collect();
    if !errors.is_empty() {
        let msg = errors.join(", ");
        if msg.to_lowercase().contains("not authorized") {
            return Err(Error::login(KEY, msg.trim_end_matches('.').to_string()));
        }
        if !msg.eq_ignore_ascii_case("dependency: unspecified") {
            return Err(Error::extract(KEY, format!("Error(s) while querying API: {msg}")));
        }
    }
    graphql_to_legacy(&data)
}

fn graphql_to_legacy(data: &Value) -> Result<Value> {
    let mut result = data.pointer("/data/tweetResult/result").filter(|v| v.is_object()).cloned().unwrap_or(json!({}));
    if result.get("tombstone").is_some() || result.str_at("/__typename").as_deref() == Some("TweetTombstone") {
        let cause = result.str_at("/tombstone/text/text").map(|t| t.trim_end_matches(". Learn more").to_string());
        let cause = cause.as_deref().unwrap_or("tweet unavailable (deleted, suspended or age-restricted)");
        return Err(Error::extract(KEY, format!("Twitter API says: {cause}")));
    }
    match result.str_at("/__typename").as_deref() {
        Some("TweetUnavailable") => {
            return Err(match result.str_at("/reason").as_deref() {
                Some("NsfwLoggedOut" | "NsfwViewerHasNoStatedAge") => Error::login(KEY, "NSFW tweet requires authentication"),
                Some("Protected") => Error::login(KEY, "You are not authorized to view this protected tweet"),
                r => Error::extract(KEY, r.unwrap_or("Requested tweet is unavailable").to_string()),
            });
        }
        Some("TweetWithVisibilityResults") => result = result.get("tweet").cloned().unwrap_or(json!({})),
        _ => {}
    }
    let mut status = result.get("legacy").filter(|v| v.is_object()).cloned().unwrap_or(json!({}));
    if status.as_object().is_none_or(|o| o.is_empty()) {
        return Err(Error::extract(KEY, "Requested tweet is unavailable"));
    }
    for (key, ptr) in [
        ("user", "/core/user_results/result/legacy"),
        ("card", "/card/legacy"),
        ("quoted_status", "/quoted_status_result/result/legacy"),
    ] {
        if let Some(v) = result.pointer(ptr).filter(|v| v.is_object()) {
            status[key] = v.clone();
        }
    }
    if let Some(rt) = result.pointer("/legacy/retweeted_status_result/result").filter(|v| v.is_object()) {
        let mut rs = rt.pointer("/legacy").cloned().unwrap_or(json!({}));
        if let Some(u) = rt.pointer("/core/user_results/result/legacy") {
            rs["user"] = u.clone();
        }
        status["retweeted_status"] = rs;
    }
    // binding_values: list of {key, value} -> map
    if let Some(bv) = status.pointer("/card/binding_values").and_then(Value::as_array) {
        let map: serde_json::Map<String, Value> =
            bv.iter().filter_map(|b| Some((b.str_at("/key")?, b.get("value")?.clone()))).collect();
        status["card"]["binding_values"] = Value::Object(map);
    }
    if let Some(n) = result.u64_at("/views/count") {
        status["view_count"] = json!(n);
    }
    Ok(status)
}

// ------------------------------------------------------------------- building

/// `Wed May 15 06:57:40 +0000 2024` (legacy) or ISO 8601 (syndication).
fn parse_created_at(s: &str) -> Option<i64> {
    let p: Vec<&str> = s.split_whitespace().collect();
    let t = if p.len() == 6 {
        unified_timestamp(&format!("{} {} {} {} {}", p[2], p[1], p[5], p[3], p[4]))
    } else {
        unified_timestamp(s)
    };
    t.map(|t| t as i64)
}

/// yt-dlp: strip t.co links, truncate to 72 chars, prefix the uploader.
fn make_title(text: &str, uploader: Option<&str>) -> String {
    let t = URL_JUNK_RE.replace_all(text, "").into_owned();
    let t = if t.chars().count() > 72 { format!("{}...", t.chars().take(69).collect::<String>()) } else { t };
    match uploader {
        Some(u) => format!("{u} - {t}"),
        None => t,
    }
}

async fn build(c: &Client, twid: &str, url: &str, status: Value) -> Result<Extracted> {
    let status = status.get("retweeted_status").filter(|v| v.is_object()).cloned().unwrap_or(status);
    let description = status.str_at("/full_text").or_else(|| status.str_at("/text")).unwrap_or_default().replace('\n', " ");
    let uploader = status.str_at("/user/name");
    let uploader_id = status.str_at("/user/screen_name");
    let base = Info {
        id: twid.to_string(),
        title: make_title(&description, uploader.as_deref()),
        description: Some(description),
        uploader,
        timestamp: status.str_at("/created_at").as_deref().and_then(parse_created_at),
        channel_id: status.str_at("/user_id_str").or_else(|| status.str_at("/user/id_str")),
        uploader_url: uploader_id.as_ref().map(|u| format!("https://twitter.com/{u}")),
        uploader_id,
        view_count: status.u64_at("/view_count"),
        like_count: status.u64_at("/favorite_count"),
        repost_count: status.u64_at("/retweet_count"),
        comment_count: status.u64_at("/reply_count"),
        age_limit: Some(if status.get("possibly_sensitive").and_then(Value::as_bool) == Some(true) { 18 } else { 0 }),
        tags: status.arr_at("/entities/hashtags").iter().filter_map(|h| h.str_at("/text")).collect(),
        webpage_url: Some(url.to_string()),
        ..Default::default()
    };

    let mut medias: Vec<Value> = Vec::new();
    for root in [Some(&status), status.get("quoted_status")].into_iter().flatten() {
        medias.extend(
            root.arr_at("/extended_entities/media")
                .iter()
                .filter(|m| m.is_object() && m.str_at("/type").as_deref() != Some("photo"))
                .cloned(),
        );
    }
    medias.extend(unified_card_videos(&status));

    let entries: Vec<Info> =
        futures_util::future::join_all(medias.iter().map(|m| media_to_info(c, twid, &base, m))).await;
    let mut entries: Vec<Info> = entries.into_iter().filter(|e| !e.formats.is_empty()).collect();
    match entries.len() {
        0 => {
            if let Some(name) = status.str_at("/card/name") {
                return Err(Error::extract(KEY, format!("unsupported card type {name:?} (no direct video)")));
            }
            Err(Error::extract(KEY, "No video could be found in this tweet"))
        }
        1 => Ok(Extracted::Video(entries.remove(0))),
        _ => {
            for (i, e) in entries.iter_mut().enumerate() {
                e.title = format!("{} #{}", e.title, i + 1);
            }
            Ok(Extracted::Playlist(Playlist { id: twid.to_string(), title: Some(base.title), entries, ..Default::default() }))
        }
    }
}

/// Video media entities of a `unified_card` card.
fn unified_card_videos(status: &Value) -> Vec<Value> {
    let Some(name) = status.str_at("/card/name") else { return Vec::new() };
    if name.rsplit(':').next() != Some("unified_card") {
        return Vec::new();
    }
    let Some(raw) = status.str_at("/card/binding_values/unified_card/string_value") else { return Vec::new() };
    let Ok(card) = serde_json::from_str::<Value>(&raw) else { return Vec::new() };
    let Some(ents) = card.get("media_entities").and_then(Value::as_object) else { return Vec::new() };
    // serde_json maps are sorted; keep the JSON order like yt-dlp does
    let tail = raw.find("\"media_entities\"").map_or(raw.as_str(), |i| &raw[i..]);
    let mut v: Vec<(usize, &Value)> = ents
        .iter()
        .filter(|(_, m)| m.str_at("/type").as_deref() == Some("video"))
        .map(|(k, m)| (tail.find(&format!("\"{k}\"")).unwrap_or(usize::MAX), m))
        .collect();
    v.sort_by_key(|x| x.0);
    v.into_iter().map(|x| x.1.clone()).collect()
}

async fn media_to_info(c: &Client, twid: &str, base: &Info, media: &Value) -> Info {
    let mut info = base.clone();
    info.id = media.str_at("/id_str").or_else(|| media.str_at("/id")).unwrap_or_else(|| twid.to_string());
    info.duration = media.f64_at("/video_info/duration_millis").map(|ms| ms / 1000.0);
    let variants = media.arr_at("/video_info/variants");
    // HLS masters of this media, fetched concurrently
    let hls = futures_util::future::join_all(
        variants.iter().filter_map(|v| v.str_at("/url")).filter(|u| u.contains(".m3u8")).map(|u| async move {
            match c.get_text(&u).await {
                Ok(text) => hls_formats(&text, &u),
                Err(e) => {
                    c.debug(&format!("[{KEY}] HLS {u}: {e}"));
                    Vec::new()
                }
            }
        }),
    )
    .await;
    for v in variants {
        if let Some(u) = v.str_at("/url").filter(|u| !u.contains(".m3u8")) {
            info.formats.push(http_format(v, u));
        }
    }
    info.formats.extend(hls.into_iter().flatten());

    if let Some(media_url) = media.str_at("/media_url_https").or_else(|| media.str_at("/media_url")) {
        let thumb = |name: &str, size: Option<&Value>| Thumbnail {
            id: Some(name.to_string()),
            url: format!("{media_url}{}name={name}", if media_url.contains('?') { '&' } else { '?' }),
            width: size.and_then(|s| s.u32_at("/w").or_else(|| s.u32_at("/width"))),
            height: size.and_then(|s| s.u32_at("/h").or_else(|| s.u32_at("/height"))),
            ..Default::default()
        };
        if let Some(sizes) = media.get("sizes").and_then(Value::as_object) {
            for (name, size) in sizes {
                info.thumbnails.push(thumb(name, Some(size)));
            }
        }
        info.thumbnails.push(thumb("orig", media.get("original_info")));
    }
    info
}

/// mp4 variant: `bitrate` -> tbr, dimensions from the URL.
fn http_format(v: &Value, url: String) -> Format {
    let tbr = v.u64_at("/bitrate").or_else(|| v.u64_at("/bit_rate")).map(|b| b / 1000).filter(|&b| b > 0);
    let dims = DIM_RE.captures(&url).map(|m| (m[1].parse().ok(), m[2].parse().ok()));
    Format {
        format_id: tbr.map_or_else(|| "http".into(), |t| format!("http-{t}")),
        tbr: tbr.map(|t| t as f64),
        width: dims.and_then(|d| d.0),
        height: dims.and_then(|d| d.1),
        url,
        ..Default::default()
    }
}

/// HLS master -> formats, with yt-dlp's audio ids (`hls-audio-128000-Audio`)
/// and the audio bitrate taken from the group id.
fn hls_formats(text: &str, manifest_url: &str) -> Vec<Format> {
    let mut groups: Vec<(String, String, String)> = Vec::new(); // uri, group, name
    for line in text.lines() {
        if let Some(r) = line.trim().strip_prefix("#EXT-X-MEDIA:") {
            let a = crate::hls::parse_attrs(r);
            let get = |k: &str| a.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone()).unwrap_or_default();
            if get("TYPE") == "AUDIO" && !get("URI").is_empty() {
                groups.push((crate::utils::urljoin(manifest_url, &get("URI")), get("GROUP-ID"), get("NAME")));
            }
        }
    }
    let mut formats = crate::hls::formats_from_master(text, manifest_url, "hls", &Headers::new());
    for f in &mut formats {
        if f.vcodec.as_deref() != Some("none") {
            continue;
        }
        if let Some((_, group, name)) = groups.iter().find(|g| g.0 == f.url) {
            f.format_id = ["hls", group.as_str(), name.as_str()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("-")
                .replace(' ', "_");
            if f.tbr.is_none() {
                f.tbr = HLS_AUDIO_RE.captures(group).and_then(|m| m[1].parse::<f64>().ok()).map(|b| (b / 1000.0).floor());
            }
        }
    }
    formats
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token() {
        // values from yt-dlp's js_number_to_string
        assert_eq!(syndication_token("1577719286659006464"), "3tojuiek1l");
        assert_eq!(syndication_token("1790637656616943991"), "4c9gcitu1vq");
        assert_eq!(syndication_token("2001950365332455490"), "4upb92tr14x");
        assert_eq!(syndication_token("20"), "6dq1a2xwd93");
        assert_eq!(syndication_token("643211948184596480"), "1k4pk2jnx8j");
    }

    #[test]
    fn titles_and_dates() {
        assert_eq!(make_title("Test https://t.co/Y3KEZD7Dad", Some("Ultima")), "Ultima - Test");
        let long = "a".repeat(80);
        assert_eq!(make_title(&long, None), format!("{}...", "a".repeat(69)));
        assert_eq!(parse_created_at("2024-05-15T06:57:40.000Z"), Some(1715756260));
        assert_eq!(parse_created_at("Wed May 15 06:57:40 +0000 2024"), Some(1715756260));
    }

    #[test]
    fn variants() {
        let v = json!({"bitrate": 2176000});
        let f = http_format(&v, "https://video.twimg.com/ext_tw_video/1/pu/vid/1280x720/x.mp4?tag=12".into());
        assert_eq!((f.format_id.as_str(), f.width, f.height, f.tbr), ("http-2176", Some(1280), Some(720), Some(2176.0)));
        let gif = http_format(&json!({"bitrate": 0}), "https://video.twimg.com/tweet_video/x.mp4".into());
        assert_eq!(gif.format_id, "http");

        let master = "#EXTM3U\n#EXT-X-MEDIA:NAME=\"Audio\",TYPE=AUDIO,GROUP-ID=\"audio-128000\",AUTOSELECT=YES,URI=\"/a/mp4a/128000/x.m3u8\"\n#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=679392,BANDWIDTH=679392,RESOLUTION=1280x720,CODECS=\"mp4a.40.2,avc1.640028\",AUDIO=\"audio-128000\"\n/a/1280x720/v.m3u8\n";
        let fs = hls_formats(master, "https://video.twimg.com/a/pl.m3u8");
        let audio = fs.iter().find(|f| f.vcodec.as_deref() == Some("none")).unwrap();
        assert_eq!(audio.format_id, "hls-audio-128000-Audio");
        assert_eq!(audio.tbr, Some(128.0));
    }

    #[test]
    fn syndication_media_ids() {
        let s = json!({"id_str": "9", "conversation_count": 3, "mediaDetails": [
            {"type": "video", "video_info": {"variants": [{"url": "https://video.twimg.com/amplify_video/123/vid/a.mp4"}]}}
        ]});
        let l = syndication_to_legacy(s, "9");
        assert_eq!(l.str_at("/extended_entities/media/0/id_str").as_deref(), Some("123"));
        assert_eq!(l.u64_at("/reply_count"), Some(3));
    }

    #[test]
    fn graphql_errors() {
        let nsfw = json!({"data": {"tweetResult": {"result": {"__typename": "TweetUnavailable", "reason": "NsfwLoggedOut"}}}});
        assert!(matches!(graphql_to_legacy(&nsfw), Err(Error::LoginRequired { .. })));
        let ok = json!({"data": {"tweetResult": {"result": {"__typename": "Tweet", "views": {"count": "5"},
            "core": {"user_results": {"result": {"legacy": {"name": "N"}}}}, "legacy": {"full_text": "x"}}}}});
        let s = graphql_to_legacy(&ok).unwrap();
        assert_eq!(s.u64_at("/view_count"), Some(5));
        assert_eq!(s.str_at("/user/name").as_deref(), Some("N"));
    }
}
