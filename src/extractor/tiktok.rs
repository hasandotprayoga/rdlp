//! TikTok and Douyin extractors (port of yt-dlp `TikTokIE`, `TikTokVMIE`, `DouyinIE`).
//!
//! TikTok uses yt-dlp's default web path: one request for the video page, then
//! the `__UNIVERSAL_DATA_FOR_REHYDRATION__` JSON. The page sets the cookies
//! (`tt_chain_token`, ...) that the CDN checks; the client jar keeps them, and
//! every format gets the page as `Referer`.

use crate::client::Client;
use crate::error::{Error, OrExtract, Result};
use crate::info::{Extracted, Format, Info, Subtitle, Thumbnail};
use crate::utils::Pick;
use regex_lite::Regex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

const KEY: &str = "TikTok";
const DY: &str = "Douyin";

crate::extractor!(
    IE,
    "TikTok",
    r"^https?://(?:(?:(?:www|m)\.)?tiktokv?\.com/(?:embed/(?:v2/)?|@[^/?#]*/(?:video|photo)/|share/video/|v/|t/)|v[mt]\.tiktok\.com/)",
    extract_tiktok
);
crate::extractor!(
    DOUYIN,
    "Douyin",
    r"^https?://(?:(?:www\.)?douyin\.com/(?:video|note)/(?P<id>\d+)|v\.douyin\.com/|(?:www\.)?iesdouyin\.com/share/(?:video|note)/(?P<id2>\d+))",
    extract_douyin
);

/// A direct video URL (anything else matched by `IE` is a short link).
static VIDEO_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^https?://(?:(?:www|m)\.)?tiktokv?\.com/(?:embed(?:/v2)?|v|share/video|@(?P<user>[^/?#]*)/(?:video|photo))/(?P<id>\d+)",
    )
    .unwrap()
});
static URL_KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"v[^_]+_(?P<id>(?P<codec>[^_]+)_(?P<res>\d+p)_(?P<bitrate>\d+))").unwrap());
const UNIVERSAL_RE: &str = r#"<script[^>]+\bid="__UNIVERSAL_DATA_FOR_REHYDRATION__"[^>]*>"#;

const QUALITIES: [&str; 4] = ["360p", "540p", "720p", "1080p"];

// ---------------------------------------------------------------------------
// TikTok

/// `(user, id)` from a direct video URL.
fn parse_video_url(url: &str) -> Option<(Option<String>, String)> {
    let c = VIDEO_RE.captures(url)?;
    let user = c.name("user").map(|m| m.as_str().to_string()).filter(|s| !s.is_empty());
    Some((user, c.name("id")?.as_str().to_string()))
}

fn create_url(user: Option<&str>, id: &str) -> String {
    format!("https://www.tiktok.com/@{}/video/{id}", user.unwrap_or("_"))
}

async fn extract_tiktok(c: &Client, url: &str) -> Result<Extracted> {
    let (user, id) = match parse_video_url(url) {
        Some(x) => x,
        None => {
            // vm./vt.tiktok.com and tiktok.com/t/ short links (TikTokVMIE)
            let resp = c.http().head(url).header(reqwest::header::USER_AGENT, "facebookexternalhit/1.1").send().await?;
            let target = resp.url().to_string();
            c.debug(&format!("[{KEY}] short link -> {target}"));
            parse_video_url(&target).ok_or_else(|| {
                Error::extract(KEY, format!("short link did not redirect to a video (dead link?): {target}"))
            })?
        }
    };
    let page_url = create_url(user.as_deref(), &id);
    let (item, status) = web_data(c, &page_url).await?;
    let item = match (item, status) {
        (Some(item), 0) => item,
        (_, 10216 | 10222) => {
            return Err(Error::login(
                KEY,
                "You do not have permission to view this post. Log into an account that has access (--cookies)",
            ));
        }
        (_, 10204) => return Err(Error::extract(KEY, "Your IP address is blocked from accessing this post")),
        (_, s) => return Err(Error::extract(KEY, format!("Video not available, status code {s}"))),
    };
    let info = parse_web(&item, &page_url, &id);
    if info.formats.is_empty() {
        let msg = if item.get("imagePost").is_some_and(Value::is_object) {
            "photo/slideshow post without a music track: the images are not downloadable (yt-dlp does not support them either)"
        } else {
            "no video formats found"
        };
        return Err(Error::extract(KEY, msg));
    }
    Ok(Extracted::Video(info))
}

/// Download the page, solving the WAF challenge if served, and return
/// `(itemStruct, statusCode)` (port of `_extract_web_data_and_status`).
async fn web_data(c: &Client, url: &str) -> Result<(Option<Value>, i64)> {
    let html = get_page(c, url).await?;
    let mut data = universal_data(&html);
    if data.is_none() {
        let (wci, rci) = solve_challenge(c, &html)?;
        let retry = get_page(c, url).await;
        // the challenge cookies are meant to expire right after this request
        for name in std::iter::once(wci).chain(rci) {
            c.set_cookie("https://www.tiktok.com/", &format!("{name}=; Domain=.tiktok.com; Path=/; Max-Age=0"));
        }
        data = universal_data(&retry?);
    }
    let data = data.or_extract(KEY, "universal data for rehydration")?;
    let detail = data.get("webapp.video-detail").cloned().unwrap_or_default();
    let status = detail.get("statusCode").and_then(Value::as_i64).unwrap_or(0);
    let item = detail.pointer("/itemInfo/itemStruct").filter(|v| v.is_object()).cloned();
    if let Some(it) = &item
        && !it.get("video").is_some_and(Value::is_object)
        && it.get("isContentClassified").and_then(Value::as_bool) == Some(true)
    {
        return Err(Error::login(KEY, "This post may not be comfortable for some audiences. Log in for access (--cookies)"));
    }
    Ok((item, status))
}

async fn get_page(c: &Client, url: &str) -> Result<String> {
    c.debug(&format!("GET {url}"));
    let resp =
        c.send(c.get(url).header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")).await?;
    if resp.url().path() == "/login" {
        return Err(Error::login(KEY, "TikTok is requiring login for access to this content (--cookies)"));
    }
    Ok(resp.text().await?)
}

fn universal_data(html: &str) -> Option<Value> {
    crate::utils::search_json(html, UNIVERSAL_RE)?.get("__DEFAULT_SCOPE__").filter(|v| v.is_object()).cloned()
}

/// `class` attribute of the element with `id="<id>"`.
fn class_of_id(html: &str, id: &str) -> Option<String> {
    let tag = crate::utils::search(&format!(r#"(<[^>]+\bid=["']{}["'][^>]*>)"#, regex_lite::escape(id)), html)?;
    crate::utils::search(r#"\bclass=["']([^"']*)["']"#, &tag).map(|s| crate::utils::html_unescape(&s))
}

/// Port of `_solve_challenge_and_set_cookies`: a SHA-256 proof of work whose
/// answer goes into a cookie. Returns the cookie names set.
fn solve_challenge(c: &Client, html: &str) -> Result<(String, Option<String>)> {
    let raw = class_of_id(html, "cs").and_then(|s| b64_decode(&s)).and_then(|b| String::from_utf8(b).ok());
    let Some(raw) = raw else {
        return Err(Error::extract(
            KEY,
            if html.contains("Please wait...") {
                "Unable to extract challenge data"
            } else {
                "Unexpected response from webpage request"
            },
        ));
    };
    c.debug(&format!("[{KEY}] solving JS challenge"));
    let value = solve_challenge_json(&raw).or_extract(KEY, "challenge solution")?;
    let wci = class_of_id(html, "wci").or_extract(KEY, "challenge cookie name")?;
    let set = |n: &str, v: &str| c.set_cookie("https://www.tiktok.com/", &format!("{n}={v}; Domain=.tiktok.com; Path=/; Max-Age=120"));
    set(&wci, &value);
    let rci = match (class_of_id(html, "rci"), class_of_id(html, "rs")) {
        (Some(n), Some(v)) if !n.is_empty() && !v.is_empty() => {
            set(&n, &v);
            Some(n)
        }
        _ => None,
    };
    Ok((wci, rci))
}

/// Given the decoded challenge JSON, find `i` with `sha256(a || i) == c` and
/// return base64 of the JSON with `"d": base64(i)` added.
fn solve_challenge_json(raw: &str) -> Option<String> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let expected = b64_decode(&v.str_at("/v/c")?)?;
    let mut base = Sha256::new();
    base.update(&b64_decode(&v.str_at("/v/a")?)?);
    let n = (0..=1_000_000u32).find(|i| {
        let mut h = base.clone();
        h.update(i.to_string().as_bytes());
        h.finish()[..] == expected[..]
    })?;
    let d = b64_encode(n.to_string().as_bytes());
    let t = raw.trim();
    let body = if v.get("d").is_none() && t.ends_with('}') {
        // append, keeping the original key order (serde_json would sort keys)
        format!("{},\"d\":\"{d}\"}}", &t[..t.len() - 1])
    } else {
        let mut v = v;
        v["d"] = Value::String(d);
        serde_json::to_string(&v).ok()?
    };
    Some(b64_encode(body.as_bytes()))
}

/// `https:` for protocol-relative URLs; `None` for non-URLs.
fn abs_url(u: &str) -> Option<String> {
    if let Some(r) = u.strip_prefix("//") {
        return Some(format!("https://{r}"));
    }
    (u.starts_with("https://") || u.starts_with("http://")).then(|| u.to_string())
}

fn str_of(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn int_of(v: Option<&Value>) -> Option<i64> {
    crate::utils::num(v?).map(|n| n as i64)
}

/// yt-dlp `truncate_string(s, left)`.
fn truncate(s: &str, left: usize) -> String {
    if s.chars().count() <= left {
        return s.to_string();
    }
    let mut out: String = s.chars().take(left - 3).collect();
    out.push_str("...");
    out
}

#[derive(Debug, Default, PartialEq)]
struct UrlKey {
    format_id: String,
    vcodec: String,
    res: String,
    tbr: Option<f64>,
    quality: f64,
}

/// `_parse_url_key`: `v0..._h264_540p_1895168` -> id `h264_540p_1895168`.
fn parse_url_key(key: &str) -> Option<UrlKey> {
    let c = URL_KEY_RE.captures(key)?;
    let codec = &c["codec"];
    let res = c["res"].to_string();
    let br: Option<u64> = c["bitrate"].parse().ok();
    Some(UrlKey {
        format_id: c["id"].to_string(),
        vcodec: if codec == "bytevc1" { "h265".into() } else { codec.to_string() },
        tbr: br.map(|b| (b / 1000) as f64).filter(|b| *b > 0.0),
        quality: QUALITIES.iter().position(|q| *q == res).map_or(-1.0, |i| i as f64),
        res,
    })
}

/// Width/height from a `540p`-style resolution and the aspect ratio.
fn dims_from_res(res: &str, ratio: f64) -> Option<(u32, u32)> {
    let mut d: u32 = res.strip_suffix('p')?.parse().ok().filter(|d| *d > 0)?;
    if d == 540 {
        d = 576; // '540p' is actually 576p
    }
    Some(if ratio < 1.0 {
        let y = (d as f64 / ratio) as u32;
        (d, y - y % 2)
    } else {
        let x = (d as f64 * ratio) as u32;
        (x + x % 2, d)
    })
}

/// yt-dlp renames formats sharing an id to `id-0`, `id-1`, ... (rdlp's own
/// dedup would give `id`, `id-1`).
fn suffix_duplicate_ids(formats: &mut [Format]) {
    let mut count: HashMap<String, usize> = HashMap::new();
    for f in formats.iter() {
        *count.entry(f.format_id.clone()).or_default() += 1;
    }
    let mut idx: HashMap<String, usize> = HashMap::new();
    for f in formats.iter_mut() {
        if f.format_id.is_empty() || count[&f.format_id] < 2 {
            continue;
        }
        let i = idx.entry(f.format_id.clone()).or_default();
        f.format_id = format!("{}-{i}", f.format_id);
        *i += 1;
    }
}

/// Port of `_extract_web_formats`.
fn web_formats(item: &Value) -> Vec<Format> {
    let video = item.get("video").filter(|v| v.is_object()).unwrap_or(&Value::Null);
    let pw = video.u32_at("/width");
    let ph = video.u32_at("/height");
    let ratio = match (pw, ph) {
        (Some(w), Some(h)) => w as f64 / h as f64,
        _ => 0.5625,
    };
    let common = |id: &str, url: String| Format {
        format_id: id.into(),
        url,
        ext: Some("mp4".into()),
        vcodec: Some("h264".into()),
        acodec: Some("aac".into()),
        ..Default::default()
    };
    let mut formats: Vec<Format> = Vec::new();

    for br in video.arr_at("/bitrateInfo") {
        let urls: Vec<String> =
            br.arr_at("/PlayAddr/UrlList").iter().filter_map(|u| u.as_str().and_then(abs_url)).collect();
        if urls.is_empty() {
            continue;
        }
        let key = br.str_at("/PlayAddr/UrlKey").and_then(|k| parse_url_key(&k));
        let mut base = common(key.as_ref().map_or("", |k| k.format_id.as_str()), String::new());
        base.filesize = br.u64_at("/PlayAddr/DataSize");
        base.preference = Some(-1);
        if let Some(k) = &key {
            base.tbr = k.tbr;
            base.quality = Some(k.quality);
            base.vcodec = Some(k.vcodec.clone());
            if k.vcodec == "bytevc2" {
                // bytedance's own h266/vvc codec, as-of-yet unplayable
                base.format_note = Some("UNPLAYABLE".into());
                base.preference = Some(-100);
            }
            if let Some((w, h)) = dims_from_res(&k.res, ratio) {
                base.width = Some(w);
                base.height = Some(h);
            }
        }
        for u in urls {
            let mut f = base.clone();
            // some bytevc1 formats are video-only (yt-dlp#16622)
            if url::Url::parse(&u).is_ok_and(|p| p.path().ends_with("/media-video-hvc1/")) {
                f.acodec = Some("none".into());
            }
            f.url = u;
            formats.push(f);
        }
    }

    let play_quality = formats.iter().find(|f| pw.is_some() && f.width == pw).and_then(|f| f.quality);
    let play_urls: Vec<String> = match video.get("playAddr") {
        Some(Value::Array(a)) => a.iter().filter_map(|x| x.str_at("/src")).collect(),
        Some(Value::String(s)) => vec![s.clone()],
        _ => vec![],
    };
    for u in play_urls.iter().filter_map(|u| abs_url(u)) {
        let mut f = common("play", u);
        f.width = pw;
        f.height = ph;
        f.quality = play_quality;
        formats.push(f);
    }
    for u in [video.str_at("/downloadAddr"), video.str_at("/download/url")].into_iter().flatten().filter_map(|u| abs_url(&u)) {
        let mut f = common("download", u);
        f.format_note = Some("watermarked".into());
        f.preference = Some(-2);
        formats.push(f);
    }

    // _remove_duplicate_formats: keep the first of each URL
    let mut seen = HashSet::new();
    formats.retain(|f| seen.insert(f.url.clone()));

    if let Some(u) = item.str_at("/music/playUrl").and_then(|u| abs_url(&u)) {
        let ext = crate::utils::query_param(&u, "mime_type")
            .and_then(|m| crate::utils::mimetype_to_ext(&m.replace('_', "/")))
            .unwrap_or("m4a")
            .to_string();
        formats.push(Format {
            format_id: "audio".into(),
            acodec: Some(if ext == "m4a" { "aac".into() } else { ext.clone() }),
            vcodec: Some("none".into()),
            ext: Some(ext),
            url: u,
            ..Default::default()
        });
    }
    // broken formats, see yt-dlp#11034
    formats.retain(|f| url::Url::parse(&f.url).is_ok_and(|u| u.host_str() != Some("www.tiktok.com")));
    suffix_duplicate_ids(&mut formats);
    formats
}

/// Port of `_parse_aweme_video_web`.
fn parse_web(item: &Value, page_url: &str, id: &str) -> Info {
    let author = item.get("author").filter(|a| a.is_object());
    let pick = |a: &str, b: &str| author.and_then(|x| str_of(x.get(a))).or_else(|| str_of(item.get(b)));
    let channel = pick("nickname", "nickname");
    let channel_id = pick("secUid", "authorSecId");
    let uploader = pick("uniqueId", "author");
    let uploader_id = author
        .and_then(|x| str_of(x.get("id")).or_else(|| str_of(x.get("uid"))))
        .or_else(|| str_of(item.get("authorId")));

    let desc = item.get("desc").and_then(Value::as_str);
    let title = desc
        .filter(|d| !d.is_empty())
        .map(|d| truncate(d, 72))
        .unwrap_or_else(|| format!("TikTok video #{id}"));
    let stats = item.get("stats").or_else(|| item.get("statsV2")).unwrap_or(&Value::Null);
    let stat = |k: &str| stats.get(k).and_then(crate::utils::num).filter(|n| *n >= 0.0).map(|n| n as u64);

    let mut info = Info {
        id: id.to_string(),
        title,
        description: desc.map(str::to_string),
        channel_url: channel_id.as_ref().map(|c| format!("https://www.tiktok.com/@{c}")),
        uploader_url: uploader.as_ref().or(uploader_id.as_ref()).map(|u| format!("https://www.tiktok.com/@{u}")),
        channel,
        channel_id,
        uploader,
        uploader_id,
        // audio-only slideshows have a video duration of 0
        duration: int_of(item.pointer("/video/duration"))
            .filter(|d| *d > 0)
            .or_else(|| int_of(item.pointer("/music/duration")))
            .map(|d| d as f64),
        timestamp: int_of(item.get("createTime")),
        view_count: stat("playCount"),
        like_count: stat("diggCount"),
        repost_count: stat("shareCount"),
        comment_count: stat("commentCount"),
        webpage_url: Some(page_url.to_string()),
        formats: web_formats(item),
        ..Default::default()
    };
    info.http_headers.insert("Referer".into(), page_url.to_string());
    if let Some(n) = stat("collectCount") {
        info.extra.insert("save_count".into(), n.into());
    }
    if let Some(m) = item.get("music") {
        if let Some(t) = m.get("title").and_then(Value::as_str) {
            info.extra.insert("track".into(), t.into());
        }
        if let Some(a) = m.get("album").and_then(Value::as_str).filter(|a| !a.is_empty()) {
            info.extra.insert("album".into(), a.into());
        }
        if let Some(a) = m.get("authorName").and_then(Value::as_str).filter(|a| !a.is_empty()) {
            let artists: Vec<Value> = a.split(", ").flat_map(|x| x.split(" & ")).map(Value::from).collect();
            info.extra.insert("artists".into(), artists.into());
        }
    }
    for cid in ["thumbnail", "cover", "dynamicCover", "originCover"] {
        for src in [Some(item), item.get("video")].into_iter().flatten() {
            if let Some(u) = src.get(cid).and_then(Value::as_str).and_then(abs_url) {
                info.thumbnails.push(Thumbnail {
                    url: u,
                    id: Some(cid.into()),
                    preference: Some(if cid == "dynamicCover" { -2 } else { -1 }),
                    ..Default::default()
                });
            }
        }
    }
    // webpage subtitles, lowest preference first (json < srt < vtt)
    let mut subs: Vec<(String, usize, Subtitle)> = Vec::new();
    for s in item.arr_at("/video/subtitleInfos") {
        let Some(u) = s.str_at("/Url") else { continue };
        let (rank, ext) = sub_ext(s.str_at("/Format").as_deref());
        let lang = s.str_at("/LanguageCodeName").unwrap_or_else(|| "en".into());
        subs.push((lang, rank, Subtitle { url: u, ext: ext.map(String::from), name: None }));
    }
    subs.sort_by_key(|s| s.1);
    for (lang, _, s) in subs {
        info.subtitles.entry(lang).or_default().push(s);
    }
    info
}

/// yt-dlp's subtitle `EXT_MAP` with its preference rank.
fn sub_ext(format: Option<&str>) -> (usize, Option<&'static str>) {
    match format {
        Some("creator_caption") => (0, Some("json")),
        Some("srt") => (1, Some("srt")),
        Some("webvtt") => (2, Some("vtt")),
        _ => (usize::MAX, None),
    }
}

// ---------------------------------------------------------------------------
// Douyin

async fn extract_douyin(c: &Client, url: &str) -> Result<Extracted> {
    let m = crate::extractor::match_url(&DOUYIN, url);
    let id = match m.and_then(|m| m.name("id").or_else(|| m.name("id2")).map(|x| x.as_str().to_string())) {
        Some(id) => id,
        None => {
            // v.douyin.com short link
            let resp = c.http().head(url).send().await?;
            crate::utils::search(r"/(?:video|note)/(\d+)", resp.url().as_str()).or_extract(DY, "video id from short link")?
        }
    };
    let resp = c
        .json::<Value>(
            c.get("https://www.douyin.com/aweme/v1/web/aweme/detail/")
                .query(&[("aweme_id", id.as_str())])
                .header("Referer", "https://www.douyin.com/"),
        )
        .await;
    let detail = match resp {
        Ok(v) => v.get("aweme_detail").filter(|d| d.is_object()).cloned(),
        Err(e) => {
            c.debug(&format!("[{DY}] web detail JSON: {e}"));
            None
        }
    };
    // Like yt-dlp: without fresh cookies the API answers 403 ("Uifid Not Found");
    // generating them needs Douyin's obfuscated JS VM (__ac_signature, a_bogus).
    let detail = detail.ok_or_else(|| {
        Error::login(
            DY,
            "Douyin needs fresh cookies (not necessarily logged in, e.g. s_v_web_id) from a browser that just opened douyin.com; pass them with --cookies",
        )
    })?;
    let mut info = parse_aweme_app(&detail, "https://www.douyin.com/user/").or_extract(DY, "aweme detail")?;
    info.http_headers.insert("Referer".into(), "https://www.douyin.com/".into());
    Ok(Extracted::Video(info))
}

/// Port of `_parse_aweme_video_app` (app/API aweme JSON, used by Douyin).
fn parse_aweme_app(d: &Value, uploader_fmt: &str) -> Option<Info> {
    let id = str_of(d.get("aweme_id"))?;
    let video = d.get("video").filter(|v| v.is_object())?;
    let width = video.u32_at("/width");
    let height = video.u32_at("/height");
    let ratio = match (width, height) {
        (Some(w), Some(h)) => w as f64 / h as f64,
        _ => 0.5625,
    };
    let mut known: HashMap<String, (Option<u32>, Option<u32>)> = HashMap::new();
    let mut formats: Vec<Format> = Vec::new();

    // `extract_addr`; `meta_has_height` mirrors `add_meta.setdefault('height', ...)`
    let mut add = |addr: &Value, mut meta: Format, meta_has_height: bool| {
        let key = addr.str_at("/url_key").and_then(|k| parse_url_key(&k));
        let is_bytevc2 = key.as_ref().is_some_and(|k| k.vcodec == "bytevc2");
        let mut dims = None;
        if let Some(k) = &key {
            dims = Some(*known.entry(k.res.clone()).or_insert((addr.u32_at("/width"), addr.u32_at("/height"))));
            if !meta_has_height {
                meta.height = k.res.trim_end_matches('p').parse().ok();
            }
        }
        for u in addr.arr_at("/url_list").iter().filter_map(Value::as_str) {
            let api = u.contains("aweme/v1");
            let mut f = meta.clone();
            f.url = u.to_string();
            f.filesize = addr.u64_at("/data_size");
            f.ext = Some("mp4".into());
            f.acodec = Some("aac".into());
            if let Some(k) = &key {
                f.format_id = k.format_id.clone();
                f.vcodec = Some(k.vcodec.clone());
                f.tbr = k.tbr;
                f.quality = Some(k.quality);
            }
            if let Some((w, h)) = dims {
                f.width = w;
                f.height = h;
            }
            f.preference = Some(if is_bytevc2 { -100 } else { -1 });
            let note: Vec<&str> =
                [meta.format_note.as_deref(), api.then_some("(API)"), is_bytevc2.then_some("(UNPLAYABLE)")]
                    .into_iter()
                    .flatten()
                    .collect();
            f.format_note = (!note.is_empty()).then(|| note.join(" "));
            let ext = crate::utils::determine_ext(u).unwrap_or_else(|| "m4a".into());
            if ext == "mp3" || u.contains("-music-") {
                f.format_note = Some("Music track".into());
                f.acodec = Some(if ext == "m4a" { "aac".into() } else { ext.clone() });
                f.ext = Some(ext);
                f.vcodec = Some("none".into());
                f.width = None;
                f.height = None;
            }
            formats.push(f);
        }
    };
    let h265 = |v: &Value| {
        v.get("is_bytevc1").or_else(|| v.get("is_h265")).and_then(crate::utils::num).is_some_and(|n| n != 0.0)
    };
    let meta = |id: &str, note: &str, vcodec: &str| Format {
        format_id: id.into(),
        format_note: Some(note.into()),
        vcodec: Some(vcodec.into()),
        ..Default::default()
    };
    if let Some(a) = video.get("play_addr") {
        let mut m = meta("play_addr", "Direct video", if h265(video) { "h265" } else { "h264" });
        m.width = width;
        m.height = height;
        add(a, m, true);
    }
    if let Some(a) = video.get("download_addr") {
        let wm = video.get("has_watermark").and_then(Value::as_bool) == Some(true);
        let mut m = meta("download_addr", if wm { "Download video, watermarked" } else { "Download video" }, "h264");
        m.width = a.u32_at("/width");
        m.height = m.width.map(|w| (w as f64 / ratio) as u32); // download_addr's height is wrong
        if wm {
            m.preference = Some(-2);
        }
        add(a, m, true);
    }
    if let Some(a) = video.get("play_addr_h264") {
        add(a, meta("play_addr_h264", "Direct video", "h264"), false);
    }
    if let Some(a) = video.get("play_addr_bytevc1") {
        add(a, meta("play_addr_bytevc1", "Direct video", "h265"), false);
    }
    for br in video.arr_at("/bit_rate") {
        if let Some(a) = br.get("play_addr") {
            let gear = br.str_at("/gear_name").unwrap_or_default();
            let mut m = meta(&gear, "Playback video", if h265(br) { "h265" } else { "h264" });
            m.tbr = br.f64_at("/bit_rate").map(|b| b / 1000.0);
            m.fps = br.f64_at("/FPS");
            add(a, m, false);
        }
    }
    let mut seen = HashSet::new();
    formats.retain(|f| seen.insert(f.url.clone()));

    let author = d.get("author").unwrap_or(&Value::Null);
    let uploader = author.str_at("/unique_id");
    let uploader_id = author.str_at("/uid");
    let channel_id = author.str_at("/sec_uid");
    let stats = d.get("statistics").unwrap_or(&Value::Null);
    let stat = |k: &str| stats.u64_at(&format!("/{k}"));
    let desc = d.str_at("/desc");
    let duration = video
        .f64_at("/duration")
        .or_else(|| video.f64_at("/download_addr/duration"))
        .map(|ms| (ms / 1000.0).trunc())
        .or_else(|| d.f64_at("/music/duration"));
    let mut info = Info {
        title: desc.as_deref().map(|s| truncate(s, 72)).unwrap_or_else(|| format!("Douyin video #{id}")),
        description: desc,
        timestamp: int_of(d.get("create_time")),
        view_count: stat("play_count"),
        like_count: stat("digg_count"),
        repost_count: stat("share_count"),
        comment_count: stat("comment_count"),
        channel: author.str_at("/nickname"),
        channel_url: channel_id.as_ref().map(|c| format!("{uploader_fmt}{c}")),
        uploader_url: uploader.as_ref().or(uploader_id.as_ref()).map(|u| format!("{uploader_fmt}{u}")),
        channel_id,
        uploader,
        uploader_id,
        duration,
        formats,
        id,
        ..Default::default()
    };
    for cid in ["cover", "ai_dynamic_cover", "animated_cover", "ai_dynamic_cover_bak", "origin_cover", "dynamic_cover"] {
        for u in video.arr_at(&format!("/{cid}/url_list")).iter().filter_map(Value::as_str) {
            info.thumbnails.push(Thumbnail {
                url: u.to_string(),
                id: Some(cid.into()),
                preference: Some(if matches!(cid, "cover" | "origin_cover") { -1 } else { -2 }),
                ..Default::default()
            });
        }
    }
    for cap in video.arr_at("/cla_info/caption_infos") {
        if let Some(u) = cap.str_at("/url") {
            let ext = sub_ext(cap.str_at("/Format").as_deref()).1;
            let lang = cap.str_at("/lang").unwrap_or_else(|| "en".into());
            info.subtitles.entry(lang).or_default().push(Subtitle { url: u, ext: ext.map(String::from), name: None });
        }
    }
    Some(info)
}

// ---------------------------------------------------------------------------
// Small SHA-256 and base64 for the WAF challenge (no extra crates).

#[derive(Clone)]
struct Sha256 {
    h: [u32; 8],
    buf: Vec<u8>,
    len: u64,
}

const K256: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98,
    0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
    0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8,
    0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
    0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819,
    0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
    0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
    0xc67178f2,
];

impl Sha256 {
    fn new() -> Self {
        Self {
            h: [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19],
            buf: Vec::with_capacity(64),
            len: 0,
        }
    }

    fn block(&mut self, b: &[u8]) {
        let mut w = [0u32; 64];
        for (i, c) in b.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut s = self.h;
        for i in 0..64 {
            let [a, b, c, d, e, f, g, h] = s;
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(K256[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            s = [t1.wrapping_add(s0.wrapping_add(maj)), a, b, c, d.wrapping_add(t1), e, f, g];
        }
        for (x, y) in self.h.iter_mut().zip(s) {
            *x = x.wrapping_add(y);
        }
    }

    fn update(&mut self, data: &[u8]) {
        self.len += data.len() as u64;
        self.buf.extend_from_slice(data);
        let full = self.buf.len() / 64 * 64;
        if full > 0 {
            let blocks: Vec<u8> = self.buf.drain(..full).collect();
            for b in blocks.as_chunks::<64>().0 {
                self.block(b);
            }
        }
    }

    fn finish(mut self) -> [u8; 32] {
        let bits = self.len * 8;
        let mut pad = vec![0x80u8];
        pad.resize(64 - ((self.len as usize + 8) % 64), 0);
        pad.extend_from_slice(&bits.to_be_bytes());
        self.update(&pad);
        debug_assert!(self.buf.is_empty());
        let mut out = [0u8; 32];
        for (i, v) in self.h.iter().enumerate() {
            out[4 * i..4 * i + 4].copy_from_slice(&v.to_be_bytes());
        }
        out
    }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for ch in data.chunks(3) {
        let n = (ch[0] as u32) << 16 | (*ch.get(1).unwrap_or(&0) as u32) << 8 | *ch.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= ch.len() { B64[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

/// Lenient base64 decode (standard or URL-safe alphabet, padding optional).
fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        } as u32;
        acc = acc << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn sha256_vectors() {
        let h = |s: &[u8]| {
            let mut x = Sha256::new();
            x.update(s);
            hex(&x.finish())
        };
        assert_eq!(h(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(h(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(
            h(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(h(&[b'a'; 1000]), "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3");
        let mut x = Sha256::new();
        x.update(&[b'a'; 63]);
        x.update(&[b'a'; 937]);
        assert_eq!(hex(&x.finish()), h(&[b'a'; 1000]));
    }

    #[test]
    fn base64_roundtrip() {
        for s in ["", "f", "fo", "foo", "foob", "fooba", "foobar"] {
            assert_eq!(b64_decode(&b64_encode(s.as_bytes())).unwrap(), s.as_bytes());
        }
        assert_eq!(b64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(b64_encode(b"fo"), "Zm8=");
        assert_eq!(b64_decode("Zm8===").unwrap(), b"fo");
    }

    #[test]
    fn challenge() {
        let mut h = Sha256::new();
        h.update(b"seed1234");
        h.update(b"4242");
        let c = b64_encode(&h.finish());
        let a = b64_encode(b"seed1234");
        let raw = format!(r#"{{"v":{{"a":"{a}","c":"{c}"}},"s":1}}"#);
        let out = String::from_utf8(b64_decode(&solve_challenge_json(&raw).unwrap()).unwrap()).unwrap();
        assert_eq!(out, format!(r#"{{"v":{{"a":"{a}","c":"{c}"}},"s":1,"d":"{}"}}"#, b64_encode(b"4242")));
        let html = r#"<p id="cs" class="eyJhIjoxfQ"></p><p id="wci" class="_wafchallengeid"></p>"#;
        assert_eq!(class_of_id(html, "wci").as_deref(), Some("_wafchallengeid"));
        assert_eq!(b64_decode(&class_of_id(html, "cs").unwrap()).unwrap(), br#"{"a":1}"#);
    }

    #[test]
    fn urls() {
        let p = parse_video_url;
        assert_eq!(
            p("https://www.tiktok.com/@hankgreen1/video/7047596209028074758"),
            Some((Some("hankgreen1".into()), "7047596209028074758".into()))
        );
        assert_eq!(p("https://www.tiktok.com/@/video/7668090902816017671/"), Some((None, "7668090902816017671".into())));
        assert_eq!(p("https://www.tiktokv.com/share/video/7668090902816017671/"), Some((None, "7668090902816017671".into())));
        assert_eq!(p("https://www.tiktok.com/embed/v2/7047596209028074758").unwrap().1, "7047596209028074758");
        assert_eq!(p("https://www.tiktok.com/@a.b/photo/7374477691719814405?lang=en").unwrap().1, "7374477691719814405");
        assert_eq!(p("https://vm.tiktok.com/ZTR45GpSF/"), None);
        assert_eq!(p("https://www.tiktok.com/t/ZTRC5xgJp"), None);
        let re = Regex::new(IE.pattern).unwrap();
        for u in [
            "https://vm.tiktok.com/ZTR45GpSF/",
            "https://vt.tiktok.com/ZSe4FqkKd",
            "https://www.tiktok.com/t/ZTRC5xgJp",
            "https://m.tiktok.com/v/6748451240264420610.html",
            "https://www.tiktok.com/@hankgreen1/video/7047596209028074758",
        ] {
            assert!(re.is_match(u), "{u}");
        }
        let dy = Regex::new(DOUYIN.pattern).unwrap();
        assert!(dy.is_match("https://www.douyin.com/video/6961737553342991651"));
        assert!(dy.is_match("https://v.douyin.com/abcd/"));
    }

    #[test]
    fn url_key_and_dims() {
        let k = parse_url_key("v09044g40000c771c8bc77ue52og48eg_bytevc1_540p_668450").unwrap();
        assert_eq!(k.format_id, "bytevc1_540p_668450");
        assert_eq!(k.vcodec, "h265");
        assert_eq!(k.tbr, Some(668.0));
        assert_eq!(k.quality, 1.0);
        assert_eq!(dims_from_res("540p", 576.0 / 1024.0), Some((576, 1024)));
        assert_eq!(dims_from_res("720p", 16.0 / 9.0), Some((1280, 720)));
        assert_eq!(truncate("abcdef", 5), "ab...");
        assert_eq!(truncate("abc", 5), "abc");
    }

    #[test]
    fn web_parse() {
        let item = json!({
            "id": "1", "desc": "hello", "createTime": "1640896362",
            "author": {"id": "112", "uniqueId": "hank", "nickname": "Hank", "secUid": "MS4w"},
            "stats": {"playCount": 10, "diggCount": 2, "shareCount": 3, "commentCount": "4"},
            "music": {"duration": 21, "playUrl": "https://v77.tiktokcdn.com/x/?mime_type=audio_mpeg"},
            "video": {
                "width": 576, "height": 1024, "duration": 21,
                "cover": "https://p16/cover.image", "dynamicCover": "", "originCover": "https://p16/o.image",
                "playAddr": "https://v16-webapp-prime.tiktok.com/a/?x=1",
                "downloadAddr": "https://v16-webapp-prime.tiktok.com/dl/",
                "bitrateInfo": [{"PlayAddr": {"DataSize": "5076682", "UrlKey": "v0904_h264_540p_1895168",
                    "UrlList": ["https://v16-webapp-prime.tiktok.com/a/?x=1", "https://v19-webapp-prime.tiktok.com/a/?x=1",
                                "https://www.tiktok.com/aweme/v1/play/?x"]}}],
                "subtitleInfos": [{"Url": "https://s/vtt", "Format": "webvtt", "LanguageCodeName": "eng-US"},
                                  {"Url": "https://s/json", "Format": "creator_caption", "LanguageCodeName": "eng-US"}]
            }
        });
        let info = parse_web(&item, "https://www.tiktok.com/@_/video/1", "1");
        assert_eq!(info.title, "hello");
        assert_eq!(info.uploader.as_deref(), Some("hank"));
        assert_eq!(info.uploader_id.as_deref(), Some("112"));
        assert_eq!(info.uploader_url.as_deref(), Some("https://www.tiktok.com/@hank"));
        assert_eq!(info.channel_url.as_deref(), Some("https://www.tiktok.com/@MS4w"));
        assert_eq!(info.timestamp, Some(1640896362));
        assert_eq!(info.comment_count, Some(4));
        assert_eq!(info.duration, Some(21.0));
        let ids: Vec<&str> = info.formats.iter().map(|f| f.format_id.as_str()).collect();
        assert_eq!(ids, ["h264_540p_1895168-0", "h264_540p_1895168-1", "download", "audio"]);
        let f = &info.formats[0];
        assert_eq!((f.width, f.height, f.filesize, f.tbr), (Some(576), Some(1024), Some(5076682), Some(1895.0)));
        assert_eq!(info.formats[3].ext.as_deref(), Some("mp3"));
        assert_eq!(info.thumbnails.len(), 2);
        assert_eq!(info.subtitles["eng-US"][0].ext.as_deref(), Some("json"));
        assert_eq!(info.http_headers["Referer"], "https://www.tiktok.com/@_/video/1");
        let empty = parse_web(&json!({"desc": ""}), "u", "9");
        assert_eq!(empty.title, "TikTok video #9");
    }

    #[test]
    fn app_parse() {
        let d = json!({
            "aweme_id": "6961737553342991651", "desc": "#x", "create_time": 1620905839,
            "author": {"uid": "110403406559", "unique_id": "6897520xka", "nickname": "N", "sec_uid": "MS4w"},
            "statistics": {"play_count": 1, "digg_count": 2, "share_count": 3, "comment_count": 4},
            "video": {
                "width": 720, "height": 1280, "duration": 19133,
                "play_addr": {"url_list": ["https://a/play", "https://www.douyin.com/aweme/v1/play/?x"]},
                "download_addr": {"width": 720, "url_list": ["https://a/dl"]},
                "bit_rate": [{"gear_name": "normal_720_0", "bit_rate": 1500000, "is_bytevc1": 0,
                    "play_addr": {"url_key": "v0200_h264_720p_1500000", "width": 720, "height": 1280, "data_size": 100,
                                  "url_list": ["https://a/720", "https://a/play"]}}],
                "cover": {"url_list": ["https://p/c.jpeg"]}
            }
        });
        let info = parse_aweme_app(&d, "https://www.douyin.com/user/").unwrap();
        assert_eq!(info.duration, Some(19.0));
        assert_eq!(info.uploader_url.as_deref(), Some("https://www.douyin.com/user/6897520xka"));
        let ids: Vec<&str> = info.formats.iter().map(|f| f.format_id.as_str()).collect();
        assert_eq!(ids, ["play_addr", "play_addr", "download_addr", "h264_720p_1500000"]);
        assert_eq!(info.formats[1].format_note.as_deref(), Some("Direct video (API)"));
        assert_eq!(info.formats[2].height, Some(1280));
        assert_eq!(info.formats[3].tbr, Some(1500.0));
        assert_eq!(info.thumbnails[0].preference, Some(-1));
    }
}
