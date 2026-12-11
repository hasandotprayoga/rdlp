//! Facebook videos, reels and posts (port of yt-dlp `FacebookIE` / `FacebookReelIE`).
//!
//! One page request: the video data lives in the Relay prefetch JSON
//! (`<script data-sjs>`). Also hosts the small regex DASH parser shared with
//! the Instagram and Threads extractors (Meta's manifests have one `BaseURL`
//! per `Representation`, so every representation is a plain https format).

use crate::client::Client;
use crate::error::{Error, Result};
use crate::info::{Extracted, Format, Headers, Info, Playlist, Subtitle, Thumbnail};
use crate::utils::{Pick, html_unescape, og_search, search};
use regex_lite::Regex;
use serde_json::Value;
use std::sync::LazyLock;

const KEY: &str = "Facebook";

crate::extractor!(IE, "Facebook", r"^https?://(?:[\w-]+\.)?(?:facebook\.com|fb\.watch|fb\.com)/", extract);

/// yt-dlp's `FacebookIE._VALID_URL` (plus `/reel/`).
static ID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^https?://(?:[\w-]+\.)?facebook\.com/(?:[^#]*?#!/)?(?:",
        r"(?:permalink\.php|video/video\.php|photo\.php|video\.php|video/embed|story\.php|watch(?:/live)?/?)\?(?:.*?)(?:v|video_id|story_fbid)=",
        r"|[^/]+/videos/(?:[^/]+/)?|[^/]+/posts/|events/(?:[^/]+/)?|groups/[^/]+/(?:permalink|posts)/(?:[\da-f]+/)?|watchparty/",
        r"|(?P<reel>reel/))(?P<id>pfbid[A-Za-z0-9]+|\d+)"
    ))
    .unwrap()
});

/// Browser navigation headers; without them Meta serves a stripped page with
/// no media data.
pub(crate) fn navigate(req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    req.header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
        .header("Sec-Fetch-Mode", "navigate")
        .header("Sec-Fetch-Dest", "document")
        .header("Sec-Fetch-Site", "none")
}

async fn extract(c: &Client, url: &str) -> Result<Extracted> {
    let url = url.trim().replace("://m.facebook.com/", "://www.facebook.com/");
    let m = ID_RE.captures(&url);
    let mut video_id = m.as_ref().and_then(|m| m.name("id")).map(|x| x.as_str().to_string());
    // FacebookReelIE: reels are extracted from the watch page (full metadata).
    let page_url = match (&m, &video_id) {
        (Some(m), Some(id)) if m.name("reel").is_some() => format!("https://www.facebook.com/watch/?v={id}&_rdr"),
        _ => url.clone(),
    };
    c.debug(&format!("GET {page_url}"));
    let resp = c.send(navigate(c.get(&page_url))).await?;
    let final_url = resp.url().to_string();
    let html = resp.text().await?;
    if url::Url::parse(&final_url).is_ok_and(|u| u.path().starts_with("/login")) {
        return Err(Error::login(KEY, "Facebook redirected to the login page"));
    }
    if video_id.is_none() {
        // fb.watch / share links: id from the redirect target
        let fixed = final_url.replacen("://web.facebook.com/", "://www.facebook.com/", 1);
        video_id = ID_RE.captures(&fixed).and_then(|m| m.name("id")).map(|x| x.as_str().to_string());
    }

    let blobs = sjs_blobs(&html, "ScheduledServerJS");
    let datas = relay_datas(&blobs);
    let mut entries = Vec::new();
    for d in &datas {
        if ["video", "event", "nodes", "node", "mediaset"].iter().any(|k| d.get(*k).is_some()) {
            entries = parse_relay_data(d, video_id.as_deref());
            if !entries.is_empty() {
                break;
            }
        }
    }

    if entries.is_empty() {
        if let Some(msg) = search(r#"class="[^"]*uiInterstitialContent[^"]*"><div>(.*?)</div>"#, &html) {
            return Err(Error::extract(KEY, format!("The video is not available, Facebook said: \"{msg}\"")));
        }
        if html.contains(r#""is_age_gated":true"#) {
            return Err(Error::login(KEY, "This video is age-restricted and requires authentication"));
        }
        if [">You must log in to continue", r#"id="login_form""#, r#"id="loginbutton""#].iter().any(|p| html.contains(p)) {
            return Err(Error::login(KEY, "Facebook requires login to view this video"));
        }
        return Err(Error::extract(
            KEY,
            "No video found. Check if this post is accessible in your browser without being logged-in; if not, pass cookies",
        ));
    }
    // yt-dlp: browser User-Agents get rate limited on downloads
    let headers = Headers::from([("User-Agent".to_string(), "facebookexternalhit/1.1".to_string())]);
    for e in &mut entries {
        e.http_headers = headers.clone();
    }
    if entries.len() > 1 {
        let id = video_id.unwrap_or_else(|| entries[0].id.clone());
        return Ok(Extracted::Playlist(Playlist { id, entries, ..Default::default() }));
    }
    let mut info = entries.pop().unwrap_or_default();
    let vid = video_id.unwrap_or_else(|| info.id.clone());
    page_metadata(&html, &datas, &vid, &mut info);
    Ok(Extracted::Video(info))
}

// ---------------------------------------------------------------------------
// page JSON

/// Parsed `<script ... data-sjs>{...}</script>` blobs containing `needle`.
pub(crate) fn sjs_blobs(html: &str, needle: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(i) = rest.find("data-sjs>") {
        rest = &rest[i + 9..];
        let end = rest.find("</script>").unwrap_or(rest.len());
        let body = &rest[..end];
        if body.starts_with('{')
            && body.contains(needle)
            && let Ok(v) = serde_json::from_str::<Value>(body)
        {
            out.push(v);
        }
        rest = &rest[end..];
    }
    out
}

/// Visit every JSON object below `v` (depth first, document order).
pub(crate) fn walk<'a>(v: &'a Value, f: &mut impl FnMut(&'a serde_json::Map<String, Value>)) {
    match v {
        Value::Object(o) => {
            f(o);
            o.values().for_each(|x| walk(x, f));
        }
        Value::Array(a) => a.iter().for_each(|x| walk(x, f)),
        _ => {}
    }
}

/// Every `__bbox.result.data` object (Relay query results).
pub(crate) fn relay_datas(blobs: &[Value]) -> Vec<&Value> {
    let mut out = Vec::new();
    for b in blobs {
        walk(b, &mut |o| {
            if let Some(d) = o.get("__bbox").and_then(|x| x.pointer("/result/data")).filter(|d| d.is_object()) {
                out.push(d);
            }
        });
    }
    out
}

fn nonnull(v: Option<&Value>) -> Option<&Value> {
    v.filter(|x| !x.is_null())
}

/// The attachment walk of yt-dlp (`parse_attachment` over nodes, mediaset, video/event).
fn parse_relay_data(data: &Value, video_id: Option<&str>) -> Vec<Info> {
    let mut entries: Vec<Info> = Vec::new();
    let add = |media: Option<&Value>, entries: &mut Vec<Info>| {
        let Some(media) = media.filter(|m| m.str_at("/__typename").as_deref() == Some("Video")) else { return };
        if let Some(i) = parse_graphql_video(media, video_id)
            && !entries.iter().any(|e| e.id == i.id)
        {
            entries.push(i);
        }
    };

    let nodes: Vec<&Value> = match nonnull(data.get("nodes")).or_else(|| nonnull(data.get("node"))) {
        Some(Value::Array(a)) => a.iter().collect(),
        Some(v) => vec![v],
        None => vec![],
    };
    for node in nodes {
        let Some(story) = node.pointer("/comet_sections/content/story") else { continue };
        for s in [Some(story), story.get("attached_story")].into_iter().flatten() {
            for att in s.arr_at("/attachments") {
                let targets = [att.get("styles"), att.get("style_type_renderer"), att.pointer("/throwbackStyles/attachment_target_renderer")];
                for t in targets.into_iter().flatten() {
                    let Some(attachment) = t.get("attachment").filter(|a| a.is_object()) else { continue };
                    for n in attachment.arr_at("/all_subattachments/nodes") {
                        add(n.get("media"), &mut entries);
                    }
                    for a in attachment.arr_at("/target/attachments") {
                        add(a.pointer("/styles/attachment/media"), &mut entries);
                    }
                    add(attachment.get("media"), &mut entries);
                }
            }
        }
    }
    for edge in data.arr_at("/mediaset/currMedia/edges") {
        add(edge.get("node"), &mut entries);
    }
    let video = nonnull(data.pointer("/event/cover_media_renderer/cover_video")).or_else(|| nonnull(data.get("video")));
    if let Some(video) = video.filter(|v| v.is_object()) {
        let story = video.arr_at("/story/attachments");
        let atts = if story.is_empty() { video.arr_at("/creation_story/attachments") } else { story };
        for a in atts {
            add(a.get("media"), &mut entries);
        }
        if entries.is_empty() {
            entries.extend(parse_graphql_video(video, video_id));
        }
    }
    entries
}

fn parse_graphql_video(video: &Value, video_id: Option<&str>) -> Option<Info> {
    let id = video.str_at("/videoId").or_else(|| video.str_at("/id")).or_else(|| video_id.map(String::from)).unwrap_or_default();
    // reels: the playable video sits in creation_story.short_form_video_context
    let merged;
    let video = match video.pointer("/creation_story/short_form_video_context/playback_video").filter(|v| v.is_object()) {
        Some(reel) => {
            let mut v = video["creation_story"].clone();
            if let (Some(o), Some(r)) = (v.as_object_mut(), reel.as_object()) {
                let owner = o.get("short_form_video_context").and_then(|s| s.get("video_owner")).cloned();
                o.insert("owner".into(), owner.unwrap_or(Value::Null));
                o.extend(r.iter().map(|(k, x)| (k.clone(), x.clone())));
            }
            merged = v;
            &merged
        }
        None => video,
    };

    let mut formats = Vec::new();
    let legacy = video.get("videoDeliveryLegacyFields").filter(|v| v.is_object()).unwrap_or(video);
    for (key, fid) in [
        ("playable_url", "sd"),
        ("playable_url_quality_hd", "hd"),
        ("playable_url_dash", ""),
        ("browser_native_hd_url", "hd"),
        ("browser_native_sd_url", "sd"),
    ] {
        let Some(u) = legacy.str_at(&format!("/{key}")) else { continue };
        if crate::utils::determine_ext(&u).as_deref() == Some("mpd") {
            continue; // remote MPD; the inline manifest below carries the same streams
        }
        formats.push(progressive(fid, u));
    }
    if let Some(m) = ["dash_manifest", "playlist", "dash_manifest_xml_string", "manifest_xml"].iter().find_map(|k| legacy.str_at(&format!("/{k}"))) {
        formats.extend(dash_formats(&m, None));
    }
    if let Some(res) = video.pointer("/videoDeliveryResponseFragment/videoDeliveryResponseResult") {
        for m in res.arr_at("/dash_manifests") {
            if let Some(x) = m.str_at("/manifest_xml") {
                formats.extend(dash_formats(&x, None));
            }
        }
        for p in res.arr_at("/progressive_urls") {
            if let Some(u) = p.str_at("/progressive_url") {
                let q = p.str_at("/metadata/quality").unwrap_or_default().to_lowercase();
                formats.push(progressive(&q, u));
            }
        }
    }
    if formats.is_empty() {
        return None;
    }

    let mut subtitles = std::collections::BTreeMap::<String, Vec<Subtitle>>::new();
    for cap in video.arr_at("/video_available_captions_locales") {
        // auto-generated captions are yt-dlp's automatic_captions; keep only real ones
        if cap.get("localized_creation_method").is_some_and(|x| !x.is_null()) {
            continue;
        }
        if let (Some(loc), Some(u)) = (cap.str_at("/locale"), cap.str_at("/captions_url")) {
            subtitles.entry(loc).or_default().push(Subtitle { url: u, ext: None, name: cap.str_at("/localized_language") });
        }
    }

    let description = video.str_at("/savable_description/text");
    let title = video.str_at("/name");
    let mut info = Info {
        title: title.clone().or_else(|| description.clone()).unwrap_or_else(|| format!("Facebook video #{id}")),
        description: title.and(description),
        id,
        formats,
        uploader_id: video.str_at("/owner/id"),
        timestamp: video.f64_at("/publish_time").or_else(|| video.f64_at("/creation_time")).map(|t| t as i64),
        duration: video.f64_at("/playable_duration_in_ms").map(|ms| ms / 1000.0).or_else(|| video.f64_at("/length_in_second")),
        subtitles,
        ..Default::default()
    };
    if let Some(t) = video.str_at("/thumbnailImage/uri").or_else(|| video.str_at("/preferred_thumbnail/image/uri")) {
        info.thumbnails.push(Thumbnail { url: t, ..Default::default() });
    }
    Some(info)
}

fn progressive(format_id: &str, url: String) -> Format {
    // sd/hd without resolution info rank below DASH (yt-dlp: quality = q - 3)
    let q = match format_id {
        "hd" => -2.0,
        "sd" => -3.0,
        _ => -4.0,
    };
    Format { format_id: format_id.to_string(), url, quality: Some(q), ..Default::default() }
}

/// yt-dlp's `extract_metadata(webpage)`; webpage values win over the video's.
fn page_metadata(html: &str, datas: &[&Value], video_id: &str, info: &mut Info) {
    let is_media = |m: &Value| m.str_at("/id").as_deref() == Some(video_id) && m.str_at("/__typename").as_deref() == Some("Video");
    let medias: Vec<&Value> =
        datas.iter().flat_map(|p| p.arr_at("/attachments")).filter_map(|a| a.get("media")).filter(|m| is_media(m)).collect();
    let first = |ptr: &str| medias.iter().find_map(|m| m.str_at(ptr));

    let title = first("/title/text");
    let description = first("/creation_story/comet_sections/message/story/message/text")
        .or_else(|| {
            datas.iter().find_map(|p| {
                let has = p.arr_at("/attachments").iter().any(|a| a.str_at("/media/id").as_deref() == Some(video_id));
                if has { p.str_at("/message/text").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) } else { None }
            })
        })
        .or_else(|| og_search(html, "description"))
        .or_else(|| og_search(html, "twitter:description"));

    let owner = medias.iter().find_map(|m| m.get("owner").filter(|o| o.is_object())).or_else(|| {
        datas.iter().find_map(|p| {
            let named = |o: &&Value| o.str_at("/name").is_some();
            p.arr_at("/video/creation_story/attachments")
                .iter()
                .find_map(|a| a.pointer("/media/owner").filter(named))
                .or_else(|| p.as_object()?.values().find_map(|v| v.pointer("/video/owner").filter(named)))
                .or_else(|| p.arr_at("/node/actors").iter().find(|a| a.is_object()))
                .or_else(|| p.pointer("/event/event_creator").filter(|o| o.is_object()))
                .or_else(|| p.pointer("/video/creation_story/short_form_video_context/video_owner").filter(|o| o.is_object()))
        })
    });
    if let Some(u) = owner
        .and_then(|o| o.str_at("/name"))
        .or_else(|| search(r#"ownerName\s*:\s*"([^"]+)""#, html))
        .or_else(|| og_search(html, "title"))
    {
        info.uploader = Some(u);
    }
    if let Some(id) = owner.and_then(|o| o.str_at("/id")) {
        info.uploader_id = Some(id);
    }
    if let Some(ts) = search(r#"<abbr[^>]+data-utime=["'](\d+)"#, html).and_then(|s| s.parse().ok()) {
        info.timestamp = Some(ts);
    }
    if info.thumbnails.is_empty() {
        // some pages carry unretrievable lookaside thumbnails
        if let Some(t) = og_search(html, "image").or_else(|| og_search(html, "twitter:image")).filter(|t| t.contains(".jpg") || t.contains(".png")) {
            info.thumbnails.push(Thumbnail { url: t, ..Default::default() });
        }
    }
    info.view_count = search(r#"\bviewCount\s*:\s*["']([\d,.]+)"#, html)
        .or_else(|| search(r#"video_view_count["']\s*:\s*(\d+)"#, html))
        .and_then(|s| parse_count(&s));
    // feedback counts of the post whose url mentions the video
    if let Some(fb) = datas
        .iter()
        .find_map(|p| p.str_at("/url").filter(|u| u.contains(video_id)).and_then(|_| p.get("feedback")).filter(|f| f.is_object()))
    {
        info.like_count = fb.u64_at("/likers/count");
        info.comment_count = fb.u64_at("/total_comment_count");
        info.repost_count = fb.str_at("/share_count_reduced").and_then(|s| parse_count(&s));
    }

    let page_title = || {
        search(r#"<h2\s+[^>]*class="uiHeaderTitle"[^>]*>([^<]*)</h2>"#, html)
            .map(|s| html_unescape(&s))
            .or_else(|| og_search(html, "title"))
            .or_else(|| og_search(html, "twitter:title"))
            .or_else(|| crate::utils::html_title(html))
    };
    let raw = title.or_else(page_title).unwrap_or_default();
    let clean = raw.strip_suffix("Facebook").map(|s| s.trim_end()).and_then(|s| s.strip_suffix('|')).map_or(raw.as_str(), str::trim_end);
    if !clean.is_empty() {
        info.title = clean.to_string();
    } else if let Some(d) = description.as_ref().filter(|d| !d.is_empty()) {
        info.title = d.replace('\n', " ");
    }
    if description.is_some() {
        info.description = description;
    }
}

/// `1.4K` -> 1400, `19,582` -> 19582 (yt-dlp `parse_count`).
pub(crate) fn parse_count(s: &str) -> Option<u64> {
    let s = s.trim().replace(',', "");
    let (num, mul) = match s.chars().last()? {
        'K' | 'k' => (&s[..s.len() - 1], 1e3),
        'M' | 'm' => (&s[..s.len() - 1], 1e6),
        'B' | 'b' => (&s[..s.len() - 1], 1e9),
        _ => (s.as_str(), 1.0),
    };
    num.trim().parse::<f64>().ok().map(|n| (n * mul).round() as u64)
}

// ---------------------------------------------------------------------------
// DASH (shared with Instagram / Threads)

static AS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<AdaptationSet\b([^>]*)>(.*?)</AdaptationSet>").unwrap());
static REP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<Representation\b([^>]*?)(?:/>|>(.*?)</Representation>)").unwrap());
static ATTR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"([\w:]+)\s*=\s*"([^"]*)""#).unwrap());
static BASE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<BaseURL[^>]*>\s*([^<]+?)\s*</BaseURL>").unwrap());
static CHAN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"<AudioChannelConfiguration\b[^>]*\bvalue="(\d+)""#).unwrap());

fn attr<'a>(attrs: &'a str, name: &str) -> Option<&'a str> {
    ATTR_RE.captures_iter(attrs).find(|c| &c[1] == name).and_then(|c| c.get(2)).map(|m| m.as_str())
}

/// `30`, `30000/1001` -> fps.
fn parse_fraction(s: &str) -> Option<f64> {
    match s.split_once('/') {
        Some((a, b)) => {
            let (a, b) = (a.trim().parse::<f64>().ok()?, b.trim().parse::<f64>().ok()?);
            (b != 0.0).then(|| a / b)
        }
        None => s.trim().parse().ok(),
    }
}

/// `mediaPresentationDuration` of an MPD, in seconds.
pub(crate) fn dash_duration(mpd: &str) -> Option<f64> {
    search(r#"<MPD\b[^>]*\bmediaPresentationDuration="([^"]+)""#, mpd).and_then(|d| crate::utils::parse_duration(&d))
}

/// Formats from an inline single-file DASH manifest (one `BaseURL` per
/// `Representation`, as Facebook/Instagram/Threads serve them). Each
/// representation becomes a plain https format; ids are `{prefix}-{rep id}`
/// (or just the rep id without a prefix), like yt-dlp's `_parse_mpd_formats`.
pub(crate) fn dash_formats(mpd: &str, id_prefix: Option<&str>) -> Vec<Format> {
    let mut out = Vec::new();
    for set in AS_RE.captures_iter(mpd) {
        let (set_attrs, body) = (set.get(1).map_or("", |m| m.as_str()), set.get(2).map_or("", |m| m.as_str()));
        let set_base = body.find("<Representation").and_then(|i| BASE_RE.captures(&body[..i])).map(|c| c[1].to_string());
        for rep in REP_RE.captures_iter(body) {
            let ra = rep.get(1).map_or("", |m| m.as_str());
            let rbody = rep.get(2).map_or("", |m| m.as_str());
            let get = |n: &str| attr(ra, n).or_else(|| attr(set_attrs, n));
            let Some(url) = BASE_RE.captures(rbody).map(|c| c[1].to_string()).or_else(|| set_base.clone()) else { continue };
            let url = html_unescape(&url);
            if !url.starts_with("http") {
                continue;
            }
            let mime = get("mimeType").unwrap_or("");
            let content = get("contentType").unwrap_or("");
            let codecs = get("codecs").unwrap_or("");
            let is_audio = content == "audio" || mime.starts_with("audio/");
            let is_video = content == "video" || mime.starts_with("video/");
            let (mut vc, mut ac) = crate::utils::parse_codecs(codecs);
            if is_audio && vc.is_none() {
                vc = Some("none".into());
                if ac.is_none() && !codecs.is_empty() {
                    ac = Some(codecs.to_string());
                }
            } else if is_video && ac.is_none() {
                ac = Some("none".into());
                if vc.is_none() && !codecs.is_empty() {
                    vc = Some(codecs.to_string());
                }
            }
            let rid = attr(ra, "id").unwrap_or("");
            let format_id = match (id_prefix, rid) {
                (Some(p), "") => p.to_string(),
                (Some(p), r) => format!("{p}-{r}"),
                (None, r) => r.to_string(),
            };
            out.push(Format {
                format_id,
                url,
                ext: crate::utils::mimetype_to_ext(mime).map(String::from),
                width: get("width").and_then(|x| x.parse().ok()),
                height: get("height").and_then(|x| x.parse().ok()),
                fps: get("frameRate").and_then(parse_fraction).map(|f| (f * 1000.0).round() / 1000.0),
                vcodec: vc,
                acodec: ac,
                tbr: get("bandwidth").and_then(|b| b.parse::<f64>().ok()).map(|b| b / 1000.0),
                asr: get("audioSamplingRate").and_then(|x| x.parse().ok()),
                audio_channels: CHAN_RE.captures(rbody).and_then(|c| c[1].parse().ok()),
                filesize: attr(ra, "FBContentLength").and_then(|x| x.parse().ok()),
                format_note: Some(if is_audio { "DASH audio" } else { "DASH video" }.into()),
                ..Default::default()
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const MPD: &str = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT0H0M44.478S"><Period id="0">
<AdaptationSet id="0" contentType="video" frameRate="11988/400" par="1:1"><Representation id="111v" bandwidth="1872083" codecs="vp09.00.40.08.01.02.02.02.00" mimeType="video/mp4" sar="1:1" width="1080" height="1080" FBContentLength="1949801"><BaseURL>https://video.example/v1.mp4?a=1&amp;b=2</BaseURL><SegmentBase indexRange="799-938"><Initialization range="0-798"/></SegmentBase></Representation><Representation id="222v" bandwidth="348760" codecs="avc1.64001F" mimeType="video/mp4" width="360" height="360" frameRate="30"><BaseURL>https://video.example/v2.mp4</BaseURL></Representation></AdaptationSet>
<AdaptationSet segmentAlignment="true" id="1"><Representation id="333a" mimeType="audio/mp4" codecs="mp4a.40.29" audioSamplingRate="48000" bandwidth="49237"><AudioChannelConfiguration schemeIdUri="urn:mpeg:dash:23003:3:audio_channel_configuration:2011" value="2"/><BaseURL>https://video.example/a.mp4</BaseURL></Representation></AdaptationSet>
</Period></MPD>"#;

    #[test]
    fn dash() {
        let f = dash_formats(MPD, Some("dash"));
        assert_eq!(f.len(), 3);
        assert_eq!(f[0].format_id, "dash-111v");
        assert_eq!(f[0].url, "https://video.example/v1.mp4?a=1&b=2");
        assert_eq!((f[0].width, f[0].height), (Some(1080), Some(1080)));
        assert_eq!(f[0].fps, Some(29.97));
        assert_eq!(f[0].vcodec.as_deref(), Some("vp09.00.40.08.01.02.02.02.00"));
        assert_eq!(f[0].acodec.as_deref(), Some("none"));
        assert_eq!(f[0].tbr, Some(1872.083));
        assert_eq!(f[0].filesize, Some(1949801));
        assert_eq!(f[1].fps, Some(30.0));
        assert_eq!(f[2].format_id, "dash-333a");
        assert_eq!(f[2].vcodec.as_deref(), Some("none"));
        assert_eq!(f[2].acodec.as_deref(), Some("mp4a.40.29"));
        assert_eq!((f[2].asr, f[2].audio_channels), (Some(48000), Some(2)));
        assert_eq!(f[2].ext.as_deref(), Some("m4a"));
        assert_eq!(dash_formats(MPD, None)[2].format_id, "333a");
        assert_eq!(dash_duration(MPD), Some(44.478));
    }

    #[test]
    fn ids_and_counts() {
        let id = |u: &str| ID_RE.captures(u).and_then(|m| m.name("id")).map(|m| m.as_str().to_string());
        assert_eq!(id("https://www.facebook.com/watch/?v=647537299265662").as_deref(), Some("647537299265662"));
        assert_eq!(id("https://www.facebook.com/cnn/videos/10155529876156509/").as_deref(), Some("10155529876156509"));
        assert_eq!(id("https://www.facebook.com/reel/1195289147628387").as_deref(), Some("1195289147628387"));
        assert_eq!(id("https://www.facebook.com/video.php?v=274175099429670&fref=nf").as_deref(), Some("274175099429670"));
        assert_eq!(id("https://www.facebook.com/attn/posts/pfbid0j1Czf2gGDVqeQ8K").as_deref(), Some("pfbid0j1Czf2gGDVqeQ8K"));
        assert_eq!(id("https://www.facebook.com/share/v/1ABCdef/"), None);
        assert_eq!(parse_count("1.4K"), Some(1400));
        assert_eq!(parse_count("79"), Some(79));
    }
}
