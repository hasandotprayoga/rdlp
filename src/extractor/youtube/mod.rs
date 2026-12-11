//! YouTube videos and Shorts (port of yt-dlp's `YoutubeIE`, `youtube/_video.py`).
//!
//! Fast path: the watch page (metadata) and the JS-less `visionos` innertube
//! client (direct, unthrottled URLs) are fetched concurrently. When visionos
//! has no usable formats (made-for-kids, ciphered URLs, ...), the `tv_samsung`
//! client is used and its `n` / signature challenges are solved by running
//! yt-dlp's EJS solver on the player JS (see [`jsc`]).
//!
//! `RDLP_YOUTUBE_CLIENT=tv_samsung` forces the JS path, `=visionos` disables it.

mod jsc;

use crate::client::Client;
use crate::error::{Error, OrExtract, Result};
use crate::info::{Extracted, Format, Info, Subtitle, Thumbnail};
use crate::utils::{Pick, mimetype_to_ext, parse_codecs, parse_iso8601, parse_json_prefix};
use regex_lite::Regex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, LazyLock};

const KEY: &str = "Youtube";

crate::extractor!(
    IE,
    "Youtube",
    r"^(?:https?:)?//(?:(?:www|m|music)\.)?(?:youtube(?:-nocookie)?\.com/(?:watch\?(?:[^#]*?&)??v=|(?:shorts|embed|live|v|e)/)|youtu\.be/)(?P<id>[0-9A-Za-z_-]{11})(?:$|[^0-9A-Za-z_-])",
    extract
);

// ---------------------------------------------------------------------------
// innertube clients (INNERTUBE_CLIENTS in _base.py)

struct ClientDef {
    key: &'static str,
    name: &'static str,
    id: u32,
    version: &'static str,
    user_agent: &'static str,
    extra: &'static [(&'static str, &'static str)],
}

const VISIONOS: ClientDef = ClientDef {
    key: "visionos",
    name: "VISIONOS",
    id: 101,
    version: "1.02",
    user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15",
    extra: &[("deviceMake", "Apple"), ("deviceModel", "RealityDevice17,1"), ("osName", "visionOS"), ("osVersion", "26.5.23O471")],
};

const TV_SAMSUNG: ClientDef = ClientDef {
    key: "tv_samsung",
    name: "TVHTML5",
    id: 7,
    version: "5.20260707",
    user_agent: "Mozilla/5.0 (SMART-TV; Linux; Tizen 2.4.0) AppleWebKit/538.1 (KHTML, like Gecko) Version/2.4.0 TV Safari/538.1",
    extra: &[("deviceMake", "Samsung"), ("deviceModel", "UKS9800"), ("osName", "Tizen"), ("osVersion", "2.4.0")],
};

async fn player_request(c: &Client, cl: &ClientDef, id: &str, sts: Option<u64>, visitor: Option<&str>) -> Result<Value> {
    let mut client = json!({
        "clientName": cl.name, "clientVersion": cl.version, "userAgent": cl.user_agent,
        "hl": "en", "timeZone": "UTC", "utcOffsetMinutes": 0,
    });
    for (k, v) in cl.extra {
        client[*k] = json!(v);
    }
    let mut cpc = json!({"html5Preference": "HTML5_PREF_WANTS"});
    if let Some(sts) = sts {
        cpc["signatureTimestamp"] = json!(sts);
    }
    let body = json!({
        "context": {"client": client},
        "videoId": id,
        "playbackContext": {"contentPlaybackContext": cpc},
        "contentCheckOk": true,
        "racyCheckOk": true,
    });
    let mut req = c
        .post("https://www.youtube.com/youtubei/v1/player?prettyPrint=false")
        .header("content-type", "application/json")
        .header("x-youtube-client-name", cl.id.to_string())
        .header("x-youtube-client-version", cl.version)
        .header("origin", "https://www.youtube.com")
        .header("user-agent", cl.user_agent)
        .body(body.to_string());
    if let Some(v) = visitor {
        req = req.header("x-goog-visitor-id", v);
    }
    c.debug(&format!("[youtube] {id}: {} player API", cl.key));
    c.json(req).await
}

// ---------------------------------------------------------------------------
// watch page

#[derive(Default)]
struct Page {
    player_response: Option<Value>,
    initial_data: Option<Value>,
    player_url: Option<String>,
    visitor_data: Option<String>,
    og_image: Option<String>,
}

static PLAYER_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""(?:PLAYER_JS_URL|jsUrl)"\s*:\s*"(/s/player/[^"]+\.js)""#).unwrap());
static VISITOR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""VISITOR_DATA"\s*:\s*"([^"]+)""#).unwrap());
static INITIAL_PR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"ytInitialPlayerResponse\s*=\s*").unwrap());
static INITIAL_DATA_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:window\s*\[\s*["']ytInitialData["']\s*\]|ytInitialData)\s*=\s*"#).unwrap()
});

fn json_after(re: &Regex, html: &str) -> Option<Value> {
    re.find_iter(html).find_map(|m| parse_json_prefix(&html[m.end()..]))
}

fn parse_page(html: &str) -> Page {
    Page {
        player_response: json_after(&INITIAL_PR_RE, html),
        initial_data: json_after(&INITIAL_DATA_RE, html),
        player_url: PLAYER_URL_RE.captures(html).map(|c| c[1].to_string()),
        visitor_data: VISITOR_RE.captures(html).map(|c| c[1].to_string()),
        og_image: crate::utils::og_search(html, "og:image"),
    }
}

async fn fetch_page(c: &Client, id: &str) -> Result<Page> {
    let url = format!("https://www.youtube.com/watch?v={id}&bpctr=9999999999&has_verified=1");
    let html = c.get_text(&url).await?;
    Ok(parse_page(&html))
}

/// Accept-all consent and English / UTC preferences (`_initialize_pref`/`_initialize_consent`).
fn init_cookies(c: &Client) {
    let u = "https://www.youtube.com";
    if c.cookie(u, "PREF").is_none() {
        c.set_cookie(u, "PREF=hl=en&tz=UTC; Domain=.youtube.com; Path=/");
    }
    if c.cookie(u, "SOCS").is_none_or(|v| v.starts_with("CAA")) {
        c.set_cookie(u, "SOCS=CAI; Domain=.youtube.com; Path=/; Secure");
    }
}

// ---------------------------------------------------------------------------
// player JS URL

const V5_PREFIXES: &[&str] = &["player_ias", "player_es6", "tv-player", "player-plasma", "player_embed", "house_brand"];

/// Absolute player URL using yt-dlp's "recommended" variant: `tcl` for
/// 8-digit-STS players, `tv` for 5-digit ones.
fn normalize_player_url(u: &str) -> Option<String> {
    let i = u.find("/s/player/")? + "/s/player/".len();
    let (pid, path) = u[i..].split_once('/')?;
    if pid.len() < 8 || !pid.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let path = if path.contains("tcl") {
        "player_ias_tcl.vflset/en_US/base.js"
    } else if V5_PREFIXES.iter().any(|p| path.starts_with(p)) {
        "tv-player-ias.vflset/tv-player-ias.js"
    } else {
        path
    };
    Some(format!("https://www.youtube.com/s/player/{pid}/{path}"))
}

async fn player_url_from_iframe_api(c: &Client) -> Result<String> {
    let js = c.get_text("https://www.youtube.com/iframe_api").await?;
    let pid = crate::utils::search(r"player\\?/([0-9a-fA-F]{8})\\?/", &js).or_extract(KEY, "player id")?;
    Ok(format!("https://www.youtube.com/s/player/{pid}/player_ias_tcl.vflset/en_US/base.js"))
}

// ---------------------------------------------------------------------------
// playability

fn text(v: &Value) -> Option<String> {
    if let Some(s) = v.get("simpleText").and_then(Value::as_str) {
        return Some(s.to_string());
    }
    let s: String = v.get("runs")?.as_array()?.iter().filter_map(|r| r["text"].as_str()).collect();
    (!s.is_empty()).then_some(s)
}

fn status(pr: &Value) -> &str {
    pr.pointer("/playabilityStatus/status").and_then(Value::as_str).unwrap_or("")
}

fn reason(pr: &Value) -> String {
    let ps = &pr["playabilityStatus"];
    let pemr = &ps["errorScreen"]["playerErrorMessageRenderer"];
    let mut r = text(&pemr["reason"])
        .or_else(|| ps.str_at("/reason"))
        .or_else(|| ps.str_at("/errorScreen/playerInterstitialRenderer/content/interstitialViewModel/title/content"))
        .unwrap_or_default();
    if let Some(sub) = text(&pemr["subreason"])
        && sub != r
    {
        r = if r.is_empty() { sub } else { format!("{r}. {sub}") };
    }
    r
}

fn is_agegated(pr: &Value) -> bool {
    if pr.pointer("/playabilityStatus/desktopLegacyAgeGateReason").is_some() {
        return true;
    }
    let ps = &pr["playabilityStatus"];
    let needles = ["confirm your age", "age-restricted", "inappropriate", "age_verification_required", "age_check_required"];
    [&ps["status"], &ps["reason"]].iter().filter_map(|v| v.as_str()).any(|f| {
        let f = f.to_ascii_lowercase();
        needles.iter().any(|n| f.contains(n))
    })
}

fn is_members_only(pr: &Value) -> bool {
    let r = reason(pr).to_ascii_lowercase();
    r.contains("members-only") || r.contains("join this channel")
}

fn needs_login(pr: &Value) -> bool {
    status(pr) == "LOGIN_REQUIRED" || is_agegated(pr) || is_members_only(pr)
}

// ---------------------------------------------------------------------------
// formats

const QUALITIES: &[&str] = &[
    "tiny", "audio_quality_ultralow", "audio_quality_low", "audio_quality_medium", "audio_quality_high", "small", "medium",
    "large", "hd720", "hd1080", "hd1440", "hd2160", "hd2880", "highres",
];

fn quality_rank(q: &str) -> f64 {
    QUALITIES.iter().position(|x| *x == q).map_or(-1.0, |i| i as f64)
}

fn streams(pr: &Value) -> impl Iterator<Item = &Value> {
    pr.arr_at("/streamingData/formats").iter().chain(pr.arr_at("/streamingData/adaptiveFormats"))
}

/// URL of a format stream plus its encrypted signature (`s`) and target param (`sp`).
fn stream_url(f: &Value) -> Option<(String, Option<(String, String)>)> {
    if let Some(u) = f["url"].as_str() {
        return Some((u.to_string(), None));
    }
    let sc = f["signatureCipher"].as_str()?;
    let (mut url, mut s, mut sp) = (None, None, None);
    for (k, v) in url::form_urlencoded::parse(sc.as_bytes()) {
        match &*k {
            "url" => url = Some(v.into_owned()),
            "s" => s = Some(v.into_owned()),
            "sp" => sp = Some(v.into_owned()),
            _ => {}
        }
    }
    Some((url?, Some((s?, sp.unwrap_or_else(|| "signature".into())))))
}

/// Raw (undecoded) value of query parameter `name`.
fn raw_query_param<'a>(u: &'a str, name: &str) -> Option<&'a str> {
    let q = u.split_once('?')?.1.split('#').next()?;
    q.split('&').find_map(|kv| kv.split_once('=').filter(|(k, _)| *k == name).map(|(_, v)| v))
}

/// Replace (or append) query parameter `name`, keeping the rest verbatim.
fn set_query_param(u: &str, name: &str, value: &str) -> String {
    let Some((base, q)) = u.split_once('?') else { return format!("{u}?{name}={value}") };
    let mut found = false;
    let mut parts: Vec<String> = q
        .split('&')
        .map(|kv| match kv.split_once('=') {
            Some((k, _)) if k == name => {
                found = true;
                format!("{name}={value}")
            }
            _ => kv.to_string(),
        })
        .collect();
    if !found {
        parts.push(format!("{name}={value}"));
    }
    format!("{base}?{}", parts.join("&"))
}

/// `/n/<challenge>/` in a manifest URL path.
fn manifest_n(u: &str) -> Option<&str> {
    let path = u.split('?').next()?;
    let i = path.find("/n/")? + 3;
    path[i..].split('/').next().filter(|s| !s.is_empty())
}

/// Every `n` challenge and signature length in a player response.
fn collect_challenges(pr: &Value, n: &mut Vec<String>, sig: &mut Vec<usize>) {
    for f in streams(pr) {
        let Some((u, s)) = stream_url(f) else { continue };
        if let Some((s, _)) = s {
            sig.push(s.chars().count());
        }
        if let Some(v) = raw_query_param(&u, "n") {
            n.push(v.to_string());
        }
    }
    for key in ["hlsManifestUrl", "dashManifestUrl"] {
        if let Some(v) = pr["streamingData"][key].as_str().and_then(manifest_n) {
            n.push(v.to_string());
        }
    }
}

fn is_super_resolution(url: &str) -> bool {
    raw_query_param(url, "xtags").is_some_and(|x| {
        let x: String = url::form_urlencoded::parse(format!("x={x}").as_bytes()).map(|(_, v)| v.into_owned()).collect();
        x.split([':', '&']).any(|kv| kv == "sr=1")
    })
}

/// Port of `process_format_stream`: one format from an innertube stream.
fn format_from_stream(f: &Value, url: String, duration: Option<f64>) -> Format {
    let itag = f["itag"].as_u64().map(|i| i.to_string()).unwrap_or_default();
    let mut quality = f["quality"].as_str().unwrap_or("").to_string();
    if (quality.is_empty() || quality == "tiny")
        && let Some(aq) = f["audioQuality"].as_str().filter(|s| !s.is_empty())
    {
        quality = aq.to_ascii_lowercase();
    }
    if itag == "17" {
        quality = "tiny".into();
    }
    let is_drc = f["isDrc"].as_bool().unwrap_or(false);
    let super_res = is_super_resolution(&url);
    let track = &f["audioTrack"];
    let tbr = f.f64_at("/averageBitrate").or_else(|| f.f64_at("/bitrate")).filter(|b| *b > 0.0).map(|b| b / 1000.0);
    let fmt_duration = f.f64_at("/approxDurationMs").map(|d| d / 1000.0);
    let damaged = matches!((fmt_duration, duration), (Some(fd), Some(d)) if fd < (d / 2.0).floor());
    let name = f.str_at("/qualityLabel").unwrap_or_else(|| quality.trim_start_matches("audio_quality_").to_string());
    let mut track_name = track.str_at("/displayName").unwrap_or_default();
    if track["audioIsDefault"].as_bool() == Some(true) {
        track_name = format!("{track_name} (default)").trim().to_string();
    }
    let projection = f.str_at("/projectionType").map(|p| p.replace("RECTANGULAR", "").to_ascii_lowercase());
    let spatial = f.str_at("/spatialAudioType").map(|p| p.replace("SPATIAL_AUDIO_TYPE_", "").to_ascii_lowercase());
    let note: Vec<String> = [
        Some(track_name),
        Some(name),
        is_drc.then(|| "DRC".into()),
        super_res.then(|| "AI-upscaled".into()),
        projection,
        spatial,
        damaged.then(|| "DAMAGED".into()),
    ]
    .into_iter()
    .flatten()
    .filter(|s| !s.is_empty())
    .collect();
    let mut fmt = Format {
        format_id: match (is_drc, super_res) {
            (true, _) => format!("{itag}-drc"),
            (_, true) => format!("{itag}-sr"),
            _ => itag.clone(),
        },
        url,
        width: f.u32_at("/width"),
        height: f.u32_at("/height"),
        fps: f.f64_at("/fps").filter(|x| *x > 1.0),
        tbr,
        asr: f.u32_at("/audioSampleRate"),
        audio_channels: f.u32_at("/audioChannels"),
        filesize: f.u64_at("/contentLength"),
        filesize_approx: tbr.zip(fmt_duration).map(|(t, d)| (t * 1000.0 / 8.0 * d) as u64),
        format_note: (!note.is_empty()).then(|| note.join(", ")),
        language: track.str_at("/id").and_then(|i| i.split('.').next().map(str::to_string)).filter(|s| !s.is_empty()),
        quality: Some(quality_rank(&quality) - if is_drc { 0.5 } else { 0.0 }),
        preference: if damaged {
            Some(-10)
        } else if itag == "17" {
            Some(-2)
        } else {
            None
        },
        ..Default::default()
    };
    let mime = f["mimeType"].as_str().unwrap_or("");
    let (mtype, codecs) = match mime.split_once(';') {
        Some((t, rest)) => (t.trim(), rest.split_once("codecs=").map(|(_, c)| c.trim().trim_matches('"'))),
        None => (mime.trim(), None),
    };
    fmt.ext = mimetype_to_ext(mtype).map(str::to_string);
    if let Some(codecs) = codecs {
        let (v, a) = parse_codecs(codecs);
        let single = !codecs.contains(',');
        fmt.vcodec = v.or_else(|| single.then(|| "none".into()));
        fmt.acodec = a.or_else(|| single.then(|| "none".into()));
    }
    if !fmt.has_video() {
        fmt.abr = tbr;
        fmt.vbr = Some(0.0);
    } else if !fmt.has_audio() {
        fmt.vbr = tbr;
        fmt.abr = Some(0.0);
    }
    fmt
}

/// HTTPS formats of one player response (`process_https_formats`). Streams
/// whose challenges could not be solved are skipped.
fn https_formats(
    pr: &Value,
    player: Option<&jsc::Player>,
    duration: Option<f64>,
    is_live: bool,
    seen: &mut HashSet<(String, String, bool)>,
) -> Vec<Format> {
    let mut out = Vec::new();
    for f in streams(pr) {
        // live adaptive formats and OTF streams need special downloaders
        if (is_live && f.get("targetDurationSec").is_some()) || f["type"] == "FORMAT_STREAM_TYPE_OTF" {
            continue;
        }
        if f.get("drmFamilies").is_some() {
            continue;
        }
        let stream_id = (
            f["itag"].as_u64().map(|i| i.to_string()).unwrap_or_default(),
            f.str_at("/audioTrack/id").unwrap_or_default(),
            f["isDrc"].as_bool().unwrap_or(false),
        );
        if seen.contains(&stream_id) {
            continue;
        }
        let Some((mut url, sig)) = stream_url(f) else { continue };
        if let Some((s, sp)) = sig {
            let Some(solved) = player.and_then(|p| p.sig(&s)) else { continue };
            let enc: String = url::form_urlencoded::byte_serialize(solved.as_bytes()).collect();
            url = format!("{url}&{sp}={enc}");
        }
        if let Some(n) = raw_query_param(&url, "n") {
            let Some(solved) = player.and_then(|p| p.n(n)) else { continue };
            url = set_query_param(&url, "n", &solved);
        }
        seen.insert(stream_id);
        out.push(format_from_stream(f, url, duration));
    }
    out
}

static ITAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/itag/(\d+)").unwrap());

/// HLS formats (live streams, or when there is nothing else).
async fn hls_formats(c: &Client, pr: &Value, player: Option<&jsc::Player>) -> Vec<Format> {
    let Some(mut url) = pr.str_at("/streamingData/hlsManifestUrl") else { return vec![] };
    if let Some(n) = manifest_n(&url).map(str::to_string) {
        match player.and_then(|p| p.n(&n)) {
            Some(solved) => url = url.replacen(&format!("/n/{n}/"), &format!("/n/{solved}/"), 1),
            None => return vec![],
        }
    }
    let mut fmts = match crate::hls::extract_formats(c, &url, "hls", &Default::default()).await {
        Ok(f) => f,
        Err(e) => {
            c.warn(&format!("[youtube] HLS manifest: {e}"));
            return vec![];
        }
    };
    for f in &mut fmts {
        if let Some(itag) = ITAG_RE.captures(&f.url).map(|m| m[1].to_string()) {
            f.format_id = itag;
        }
    }
    fmts
}

// ---------------------------------------------------------------------------
// metadata

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |c: u8| (c as char).to_digit(16);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `@handle` from a channel URL or path (`handle_from_url`).
fn handle_from_url(u: &str) -> Option<String> {
    let decoded = pct_decode(u);
    let path = match decoded.split_once("://") {
        Some((_, r)) => r.strip_prefix("www.youtube.com").or_else(|| r.strip_prefix("youtube.com"))?,
        None => decoded.as_str(),
    };
    let h = path.strip_prefix('/')?.split(['/', '?', '#']).next()?;
    let ok = h.starts_with('@')
        && (4..=31).contains(&h.chars().count())
        && h[1..].chars().all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '.' | '-'));
    ok.then(|| h.to_string())
}

/// "like this video along with 19,536,225 other people" -> 19536225
fn parse_like_label(s: &str) -> Option<u64> {
    let i = s.find("along with ")? + "along with ".len();
    let digits: String = s[i..].chars().take_while(|c| c.is_ascii_digit() || *c == ',').filter(char::is_ascii_digit).collect();
    digits.parse().ok()
}

fn find_key<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    match v {
        Value::Object(m) => m.get(key).or_else(|| m.values().find_map(|x| find_key(x, key))),
        Value::Array(a) => a.iter().find_map(|x| find_key(x, key)),
        _ => None,
    }
}

const THUMB_NAMES: &[&str] = &[
    "maxresdefault", "hq720", "sddefault", "hqdefault", "0", "mqdefault", "default", "sd1", "sd2", "sd3", "hq1", "hq2", "hq3",
    "mq1", "mq2", "mq3", "1", "2", "3",
];

fn thumb_preference(url: &str, id: &str) -> i64 {
    let i = THUMB_NAMES.iter().position(|n| url.contains(&format!("/{id}/{n}"))).unwrap_or(THUMB_NAMES.len());
    (if url.contains(".webp") { 0 } else { -1 }) - 2 * i as i64
}

/// Returns (all thumbnails, best known-to-exist thumbnail).
fn thumbnails(prs: &[&Value], og_image: Option<String>, id: &str, is_live: bool) -> (Vec<Thumbnail>, Option<String>) {
    let mut thumbs: Vec<Thumbnail> = Vec::new();
    for pr in prs {
        for path in ["/videoDetails/thumbnail/thumbnails", "/microformat/playerMicroformatRenderer/thumbnail/thumbnails"] {
            for t in pr.arr_at(path) {
                let Some(mut u) = t.str_at("/url") else { continue };
                if u.contains("maxresdefault") {
                    u = u.split('?').next().unwrap_or(&u).to_string();
                }
                thumbs.push(Thumbnail { url: u, width: t.u32_at("/width"), height: t.u32_at("/height"), ..Default::default() });
            }
        }
    }
    if let Some(u) = og_image {
        thumbs.push(Thumbnail { url: u, ..Default::default() });
    }
    for t in &mut thumbs {
        t.preference = Some(thumb_preference(&t.url, id));
    }
    let key = |t: &Thumbnail| (t.preference.unwrap_or(0), t.width.unwrap_or(0), t.height.unwrap_or(0));
    let best = thumbs.iter().max_by_key(|t| key(t)).map(|t| t.url.clone());
    let live = if is_live { "_live" } else { "" };
    for name in THUMB_NAMES {
        for ext in ["webp", "jpg"] {
            let webp = if ext == "webp" { "_webp" } else { "" };
            let url = format!("https://i.ytimg.com/vi{webp}/{id}/{name}{live}.{ext}");
            let preference = Some(thumb_preference(&url, id));
            thumbs.push(Thumbnail { url, preference, ..Default::default() });
        }
    }
    let mut seen = HashSet::new();
    thumbs.retain(|t| seen.insert(t.url.clone()));
    thumbs.sort_by_key(key);
    for (i, t) in thumbs.iter_mut().enumerate() {
        t.id = Some(i.to_string());
    }
    (thumbs, best)
}

const SUB_FORMATS: &[&str] = &["json3", "srv1", "srv2", "srv3", "ttml", "srt", "vtt"];

/// Manual subtitle tracks (automatic captions are not part of [`Info`]).
fn subtitles(pr: &Value) -> BTreeMap<String, Vec<Subtitle>> {
    let mut out: BTreeMap<String, Vec<Subtitle>> = BTreeMap::new();
    for t in pr.arr_at("/captions/playerCaptionsTracklistRenderer/captionTracks") {
        if t["kind"] == "asr" {
            continue;
        }
        let Some(base) = t.str_at("/baseUrl") else { continue };
        let lang = t
            .str_at("/vssId")
            .map(|v| v.trim_start_matches('.').replace('.', "-"))
            .filter(|s| !s.is_empty())
            .or_else(|| t.str_at("/languageCode"));
        let Some(lang) = lang else { continue };
        let name = t.get("name").and_then(text);
        let Ok(mut u) = url::Url::parse(&crate::utils::urljoin("https://www.youtube.com", &base)) else { continue };
        let pairs: Vec<(String, String)> =
            u.query_pairs().filter(|(k, _)| k != "fmt" && k != "xosf").map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
        let entry = out.entry(lang).or_default();
        for fmt in SUB_FORMATS {
            u.query_pairs_mut().clear().extend_pairs(&pairs).append_pair("fmt", fmt);
            entry.push(Subtitle { url: u.to_string(), ext: Some((*fmt).into()), name: name.clone() });
        }
    }
    out
}

/// Language of the translatable auto-generated caption track (`a.en` -> `en`).
fn asr_language(pr: &Value) -> Option<String> {
    pr.arr_at("/captions/playerCaptionsTracklistRenderer/captionTracks")
        .iter()
        .filter(|t| t["kind"] == "asr" && t["isTranslatable"].as_bool() == Some(true))
        .find_map(|t| {
            let code = t.str_at("/vssId").map(|v| v.trim_start_matches('.').replace('.', "-")).or_else(|| t.str_at("/languageCode"))?;
            Some(code.strip_prefix("a-").unwrap_or(&code).to_string()).filter(|s| !s.is_empty())
        })
}

// ---------------------------------------------------------------------------

/// A JS-less response is enough when it is playable and every stream has a
/// direct URL without an `n` challenge.
fn usable(pr: &Value, id: &str) -> bool {
    if pr.str_at("/videoDetails/videoId").as_deref() != Some(id) || status(pr) != "OK" {
        return false;
    }
    if pr["videoDetails"]["isLive"].as_bool() == Some(true) {
        return pr.str_at("/streamingData/hlsManifestUrl").is_some();
    }
    let mut any_video = false;
    for f in streams(pr) {
        match f["url"].as_str() {
            Some(u) if raw_query_param(u, "n").is_none() => {
                any_video |= f.str_at("/mimeType").is_some_and(|m| m.starts_with("video/"));
            }
            _ => return false,
        }
    }
    any_video
}

/// tv_samsung player response with its JS challenges solved.
async fn js_path(c: &Client, id: &str, page: &Page, visitor: Option<&str>) -> Result<(Value, Arc<jsc::Player>)> {
    let player_url = match page.player_url.as_deref().and_then(normalize_player_url) {
        Some(u) => u,
        None => player_url_from_iframe_api(c).await?,
    };
    let player = jsc::load_player(c, &player_url).await?;
    let pr = player_request(c, &TV_SAMSUNG, id, player.sts, visitor).await?;
    let ad = preroll_ad_seconds(&pr).min(60.0);
    let (mut n, mut sig) = (Vec::new(), Vec::new());
    collect_challenges(&pr, &mut n, &mut sig);
    player.solve(c, &n, &sig).await?;
    let mut pr = pr;
    if ad > 0.0 {
        // URLs answer 403 until the (virtual) pre-roll ad has been "watched";
        // the downloader waits for `available_at`, extraction returns at once.
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        pr["__rdlp_available_at"] = Value::from((now + ad).ceil() as i64);
    }
    Ok((pr, player))
}

/// Seconds of pre-roll ads (or until they can be skipped) before the stream
/// URLs of a player response become valid (`_get_available_at_timestamp`).
fn preroll_ad_seconds(pr: &Value) -> f64 {
    let mut renderers: Vec<&Value> = Vec::new();
    for p in pr.arr_at("/adPlacements") {
        if p.str_at("/adPlacementRenderer/config/adPlacementConfig/kind").as_deref() == Some("AD_PLACEMENT_KIND_START") {
            renderers.extend(p.pointer("/adPlacementRenderer/renderer/instreamVideoAdRenderer"));
        }
    }
    for s in pr.arr_at("/adSlots") {
        if s.str_at("/adSlotRenderer/adSlotMetadata/triggerEvent").as_deref() != Some("SLOT_TRIGGER_EVENT_BEFORE_CONTENT") {
            continue;
        }
        let Some(rc) = s.pointer("/adSlotRenderer/fulfillmentContent/fulfilledLayout/playerBytesAdLayoutRenderer/renderingContent")
        else {
            continue;
        };
        renderers.extend(rc.get("instreamVideoAdRenderer"));
        for l in rc.arr_at("/playerBytesSequentialLayoutRenderer/sequentialLayouts") {
            renderers.extend(l.pointer("/playerBytesAdLayoutRenderer/renderingContent/instreamVideoAdRenderer"));
        }
    }
    renderers
        .iter()
        .filter_map(|r| {
            r.f64_at("/skipOffsetMilliseconds").map(|ms| ms / 1000.0).or_else(|| {
                let pv = r["playerVars"].as_str()?;
                url::form_urlencoded::parse(pv.as_bytes()).filter(|(k, _)| k == "length_seconds").last()?.1.parse().ok()
            })
        })
        .sum()
}

async fn extract(c: &Client, url: &str) -> Result<Extracted> {
    let id = crate::extractor::match_url(&IE, url)
        .and_then(|m| m.name("id").map(|x| x.as_str().to_string()))
        .or_extract(KEY, "video id")?;
    init_cookies(c);
    let forced = std::env::var("RDLP_YOUTUBE_CLIENT").unwrap_or_default();
    let (page, vis) = tokio::join!(fetch_page(c, &id), async {
        if forced == "tv_samsung" { None } else { Some(player_request(c, &VISIONOS, &id, None, None).await) }
    });
    let page = page.unwrap_or_else(|e| {
        c.warn(&format!("[youtube] {id}: unable to download webpage: {e}"));
        Page::default()
    });
    let mut vis = match vis {
        Some(Ok(v)) => Some(v),
        Some(Err(e)) => {
            c.warn(&format!("[youtube] {id}: visionos player API: {e}"));
            None
        }
        None => None,
    };
    // The concurrent request had no visitor data (and no session cookies);
    // some videos then get a bot check. Retry the way yt-dlp sends it.
    if let Some(v) = vis.as_ref().filter(|v| status(v) != "OK" && !is_agegated(v))
        && let Some(vd) = page.visitor_data.as_deref()
    {
        c.debug(&format!("[youtube] {id}: visionos: {}; retrying with visitor data", reason(v)));
        match player_request(c, &VISIONOS, &id, None, Some(vd)).await {
            Ok(v) => vis = Some(v),
            Err(e) => c.warn(&format!("[youtube] {id}: visionos player API: {e}")),
        }
    }

    let vis_usable = vis.as_ref().is_some_and(|v| usable(v, &id));
    if !vis_usable {
        // other clients won't help without an account
        if let Some(p) = vis.iter().chain(page.player_response.iter()).find(|p| is_agegated(p) || is_members_only(p)) {
            return Err(Error::login(KEY, format!("{id}: {}", reason(p))));
        }
    }

    // player responses with streaming data, best first
    let mut prs: Vec<(Value, Option<Arc<jsc::Player>>)> = Vec::new();
    // Try the JS client unless the video is plainly unavailable (e.g. deleted)
    let page_ok = page.player_response.as_ref().map(|p| status(p) == "OK");
    let worth_js = forced == "tv_samsung" || vis.as_ref().is_none_or(|v| status(v) == "OK") || page_ok != Some(false);
    if !vis_usable && forced != "visionos" && worth_js {
        let visitor = page.visitor_data.clone().or_else(|| vis.as_ref().and_then(|v| v.str_at("/responseContext/visitorData")));
        match js_path(c, &id, &page, visitor.as_deref()).await {
            Ok((pr, player)) if pr.str_at("/videoDetails/videoId").as_deref() == Some(id.as_str()) => prs.push((pr, Some(player))),
            Ok(_) => c.warn(&format!("[youtube] {id}: tv_samsung returned a different video")),
            Err(e) => c.warn(&format!("[youtube] {id}: JS challenge path failed: {e}")),
        }
    }
    if let Some(v) = vis.filter(|v| v.str_at("/videoDetails/videoId").as_deref() == Some(id.as_str())) {
        prs.push((v, None));
    }

    let all: Vec<&Value> = prs.iter().map(|(p, _)| p).chain(page.player_response.iter()).collect();
    let first = |ptr: &str| all.iter().find_map(|p| p.pointer(ptr).filter(|v| !v.is_null()));
    let first_str = |ptr: &str| all.iter().find_map(|p| p.str_at(ptr));
    let is_live = first("/videoDetails/isLive").and_then(Value::as_bool).unwrap_or(false);
    if first("/videoDetails/isUpcoming").and_then(Value::as_bool) == Some(true) {
        let r = all.iter().map(|p| reason(p)).find(|r| !r.is_empty());
        return Err(Error::Other(format!("[youtube] {id}: {}", r.as_deref().unwrap_or("this live event has not started yet"))));
    }
    let duration = first_str("/videoDetails/lengthSeconds")
        .or_else(|| first_str("/microformat/playerMicroformatRenderer/lengthSeconds"))
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|d| *d > 0.0);

    let mut formats = Vec::new();
    let mut seen = HashSet::new();
    for (pr, player) in prs.iter().filter(|(p, _)| status(p) == "OK") {
        let start = formats.len();
        formats.extend(https_formats(pr, player.as_deref(), duration, is_live, &mut seen));
        if let Some(at) = pr.get("__rdlp_available_at").and_then(Value::as_i64) {
            formats[start..].iter_mut().for_each(|f: &mut Format| f.available_at = Some(at));
        }
    }
    if is_live || formats.is_empty() {
        for (pr, player) in prs.iter().filter(|(p, _)| status(p) == "OK") {
            let hls = hls_formats(c, pr, player.as_deref()).await;
            if !hls.is_empty() {
                formats.extend(hls);
                break;
            }
        }
    }
    if formats.is_empty() {
        if let Some(p) = all.iter().find(|p| status(p) != "OK") {
            let r = Some(reason(p)).filter(|r| !r.is_empty()).unwrap_or_else(|| status(p).to_string());
            if needs_login(p) {
                return Err(Error::login(KEY, format!("{id}: {r}")));
            }
            return Err(Error::extract(KEY, format!("{id}: {r}")));
        }
        if prs.iter().any(|(p, _)| p.pointer("/streamingData/licenseInfos").is_some()) {
            return Err(Error::extract(KEY, format!("{id}: this video is DRM protected")));
        }
        let what = if is_live { "live stream has no HLS formats" } else { "no playable formats" };
        return Err(Error::extract(KEY, format!("{id}: {what}")));
    }

    let mf = |k: &str| first(&format!("/microformat/playerMicroformatRenderer/{k}"));
    let mf_str = |k: &str| mf(k).and_then(Value::as_str).map(str::to_string);
    let contents = page
        .initial_data
        .as_ref()
        .and_then(|d| d.pointer("/contents/twoColumnWatchNextResults/results/results/contents"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let vpir = contents.iter().find_map(|x| x.get("videoPrimaryInfoRenderer"));
    let vor = contents.iter().find_map(|x| x.pointer("/videoSecondaryInfoRenderer/owner/videoOwnerRenderer"));

    let channel_id = first_str("/videoDetails/channelId")
        .or_else(|| mf_str("externalChannelId"))
        .filter(|s| s.len() == 24 && s.starts_with("UC"));
    let channel = vor
        .and_then(|v| text(&v["title"]))
        .or_else(|| mf_str("ownerChannelName"))
        .or_else(|| first_str("/videoDetails/author"));
    let handle = mf("ownerProfileUrl").and_then(Value::as_str).and_then(handle_from_url).or_else(|| {
        let v = vor?;
        ["/navigationEndpoint/browseEndpoint/canonicalBaseUrl", "/navigationEndpoint/commandMetadata/webCommandMetadata/url"]
            .iter()
            .find_map(|p| v.str_at(p).as_deref().and_then(handle_from_url))
    });
    let like_count = mf("likeCount").and_then(crate::utils::num).map(|n| n as u64).or_else(|| {
        let label = find_key(vpir?, "likeButtonViewModel").and_then(|v| find_key(v, "accessibilityText"))?.as_str()?;
        parse_like_label(label)
    });
    let upload = mf_str("uploadDate").or_else(|| mf_str("publishDate")).unwrap_or_default();
    let timestamp = upload.contains('T').then(|| parse_iso8601(&upload)).flatten().map(|t| t as i64);
    let upload_date = (timestamp.is_none() && upload.len() >= 10).then(|| upload[..10].replace('-', ""));
    let tags: Vec<String> = first("/videoDetails/keywords")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|k| k.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let (thumbs, thumbnail) = thumbnails(&all, page.og_image.clone(), &id, is_live);
    let subs = prs.iter().map(|(p, _)| subtitles(p)).find(|s| !s.is_empty()).unwrap_or_default();
    // the translatable auto-generated track is in the original audio language
    if let Some(lang) = prs.iter().find_map(|(p, _)| asr_language(p)) {
        for f in formats.iter_mut().filter(|f| f.has_audio() && f.language.is_none()) {
            f.language = Some(lang.clone());
        }
    }

    let info = Info {
        title: first_str("/videoDetails/title")
            .or_else(|| mf("title").and_then(text))
            .or_else(|| vpir.and_then(|v| text(&v["title"])))
            .unwrap_or_default(),
        description: first("/videoDetails/shortDescription").and_then(Value::as_str).map(str::to_string),
        uploader: channel.clone(),
        uploader_url: handle.as_ref().map(|h| format!("https://www.youtube.com/{h}")),
        uploader_id: handle,
        channel,
        channel_url: channel_id.as_ref().map(|c| format!("https://www.youtube.com/channel/{c}")),
        channel_id,
        duration,
        view_count: first_str("/videoDetails/viewCount").or_else(|| mf_str("viewCount")).and_then(|s| s.parse().ok()),
        like_count,
        timestamp,
        upload_date,
        thumbnail,
        thumbnails: thumbs,
        tags,
        age_limit: Some(if mf("isFamilySafe").and_then(Value::as_bool) == Some(false) { 18 } else { 0 }),
        is_live: Some(is_live),
        webpage_url: Some(format!("https://www.youtube.com/watch?v={id}")),
        subtitles: subs,
        formats,
        id,
        ..Default::default()
    };
    Ok(Extracted::Video(info))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id_of(u: &str) -> Option<String> {
        crate::extractor::match_url(&IE, u).and_then(|m| m.name("id").map(|x| x.as_str().to_string()))
    }

    #[test]
    fn url_ids() {
        for (u, id) in [
            ("https://www.youtube.com/watch?v=jNQXAC9IVRw", "jNQXAC9IVRw"),
            ("https://www.youtube.com/watch?app=desktop&v=jNQXAC9IVRw&t=1s", "jNQXAC9IVRw"),
            ("https://www.youtube.com/watch?v=YE7VzlLtp-4&v=BaW_jenozKc", "YE7VzlLtp-4"),
            ("https://youtu.be/dQw4w9WgXcQ?si=abc", "dQw4w9WgXcQ"),
            ("https://www.youtube.com/shorts/BGQWPY4IigY", "BGQWPY4IigY"),
            ("https://m.youtube.com/shorts/BGQWPY4IigY?feature=share", "BGQWPY4IigY"),
            ("https://www.youtube.com/embed/dQw4w9WgXcQ", "dQw4w9WgXcQ"),
            ("https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ?rel=0", "dQw4w9WgXcQ"),
            ("https://www.youtube.com/live/dQw4w9WgXcQ?feature=share", "dQw4w9WgXcQ"),
            ("https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=RDAMVM", "dQw4w9WgXcQ"),
        ] {
            assert_eq!(id_of(u).as_deref(), Some(id), "{u}");
        }
        assert!(id_of("https://www.youtube.com/watch?v=short").is_none());
        assert!(id_of("https://www.youtube.com/@channel").is_none());
    }

    #[test]
    fn player_urls() {
        assert_eq!(
            normalize_player_url("/s/player/6a2b8527/player_es6_tcl.vflset/en_US/base.js").as_deref(),
            Some("https://www.youtube.com/s/player/6a2b8527/player_ias_tcl.vflset/en_US/base.js")
        );
        assert_eq!(
            normalize_player_url("/s/player/b6fad11a/player_ias.vflset/de_DE/base.js").as_deref(),
            Some("https://www.youtube.com/s/player/b6fad11a/tv-player-ias.vflset/tv-player-ias.js")
        );
        assert_eq!(normalize_player_url("/s/player/zz/base.js"), None);
    }

    #[test]
    fn query_helpers() {
        let u = "https://x.googlevideo.com/videoplayback?a=1&n=abc&mn=sn-1%2Csn-2";
        assert_eq!(raw_query_param(u, "n"), Some("abc"));
        assert_eq!(raw_query_param(u, "mn"), Some("sn-1%2Csn-2"));
        assert_eq!(set_query_param(u, "n", "xyz"), "https://x.googlevideo.com/videoplayback?a=1&n=xyz&mn=sn-1%2Csn-2");
        assert_eq!(set_query_param("https://a/b?x=1", "n", "q"), "https://a/b?x=1&n=q");
        assert_eq!(
            manifest_n("https://manifest.googlevideo.com/api/manifest/hls_variant/id/1/n/AbC_d/file/index.m3u8"),
            Some("AbC_d")
        );
        assert_eq!(manifest_n("https://manifest.googlevideo.com/api/manifest/hls_variant/id/1/file/index.m3u8"), None);
        assert!(is_super_resolution("https://x/videoplayback?xtags=sr%3D1&itag=1"));
        assert!(!is_super_resolution("https://x/videoplayback?xtags=drc%3D1&itag=1"));
    }

    #[test]
    fn cipher() {
        let f = json!({"signatureCipher": "s=AB%3DC&sp=sig&url=https%3A%2F%2Fr1.googlevideo.com%2Fvideoplayback%3Fitag%3D18%26n%3Dxy"});
        let (u, s) = stream_url(&f).unwrap();
        assert_eq!(u, "https://r1.googlevideo.com/videoplayback?itag=18&n=xy");
        assert_eq!(s, Some(("AB=C".into(), "sig".into())));
    }

    #[test]
    fn stream_format() {
        let f = json!({
            "itag": 251, "mimeType": "audio/webm; codecs=\"opus\"", "bitrate": 140000, "averageBitrate": 106064,
            "audioQuality": "AUDIO_QUALITY_MEDIUM", "quality": "tiny", "audioSampleRate": "48000", "audioChannels": 2,
            "contentLength": "252182", "approxDurationMs": "19021",
            "audioTrack": {"displayName": "English original", "id": "en.4", "audioIsDefault": true}
        });
        let fmt = format_from_stream(&f, "https://x/videoplayback?itag=251".into(), Some(19.0));
        assert_eq!(fmt.format_id, "251");
        assert_eq!(fmt.ext.as_deref(), Some("webm"));
        assert_eq!(fmt.vcodec.as_deref(), Some("none"));
        assert_eq!(fmt.acodec.as_deref(), Some("opus"));
        assert_eq!(fmt.abr, Some(106.064));
        assert_eq!(fmt.asr, Some(48000));
        assert_eq!(fmt.language.as_deref(), Some("en"));
        assert_eq!(fmt.format_note.as_deref(), Some("English original (default), medium"));
        assert_eq!(fmt.quality, Some(3.0));

        let v = json!({"itag": 137, "mimeType": "video/mp4; codecs=\"avc1.640028\"", "quality": "hd1080",
            "qualityLabel": "1080p", "width": 1920, "height": 1080, "fps": 25, "isDrc": false});
        let fmt = format_from_stream(&v, "u".into(), None);
        assert_eq!((fmt.width, fmt.height, fmt.fps), (Some(1920), Some(1080), Some(25.0)));
        assert_eq!(fmt.acodec.as_deref(), Some("none"));
        assert_eq!(fmt.format_note.as_deref(), Some("1080p"));

        let m = json!({"itag": 18, "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"", "quality": "medium"});
        let fmt = format_from_stream(&m, "u".into(), None);
        assert_eq!((fmt.vcodec.as_deref(), fmt.acodec.as_deref()), (Some("avc1.42001E"), Some("mp4a.40.2")));
    }

    #[test]
    fn metadata_helpers() {
        assert_eq!(handle_from_url("http://www.youtube.com/@RickAstleyYT").as_deref(), Some("@RickAstleyYT"));
        assert_eq!(handle_from_url("/@jawed").as_deref(), Some("@jawed"));
        assert_eq!(handle_from_url("/channel/UC4QobU6STFB0P71PMvOGN5A"), None);
        assert_eq!(handle_from_url("/@%E3%81%82%E3%81%84%E3%81%86").as_deref(), Some("@あいう"));
        assert_eq!(parse_like_label("like this video along with 19,536,225 other people"), Some(19536225));
        assert_eq!(text(&json!({"runs": [{"text": "a"}, {"text": "b"}]})).as_deref(), Some("ab"));
        assert_eq!(thumb_preference("https://i.ytimg.com/vi_webp/x/maxresdefault.webp", "x"), 0);
        assert_eq!(thumb_preference("https://i.ytimg.com/vi/x/hqdefault.jpg", "x"), -7);
    }

    #[test]
    fn preroll_ads() {
        let pr = json!({
            "adPlacements": [
                {"adPlacementRenderer": {"config": {"adPlacementConfig": {"kind": "AD_PLACEMENT_KIND_START"}},
                    "renderer": {"instreamVideoAdRenderer": {"skipOffsetMilliseconds": 5000, "playerVars": "length_seconds=30"}}}},
                {"adPlacementRenderer": {"config": {"adPlacementConfig": {"kind": "AD_PLACEMENT_KIND_END"}},
                    "renderer": {"instreamVideoAdRenderer": {"playerVars": "length_seconds=15"}}}}
            ],
            "adSlots": [{"adSlotRenderer": {"adSlotMetadata": {"triggerEvent": "SLOT_TRIGGER_EVENT_BEFORE_CONTENT"},
                "fulfillmentContent": {"fulfilledLayout": {"playerBytesAdLayoutRenderer": {"renderingContent": {
                    "instreamVideoAdRenderer": {"playerVars": "a=1&length_seconds=6"}}}}}}}]
        });
        assert_eq!(preroll_ad_seconds(&pr), 11.0);
        assert_eq!(preroll_ad_seconds(&json!({})), 0.0);
    }

    #[test]
    fn playability() {
        let pr = json!({"playabilityStatus": {"status": "LOGIN_REQUIRED", "reason": "Sign in to confirm your age"}});
        assert!(is_agegated(&pr) && needs_login(&pr));
        let pr = json!({"playabilityStatus": {"status": "UNPLAYABLE", "errorScreen": {"playerErrorMessageRenderer": {
            "reason": {"simpleText": "Video unavailable"}, "subreason": {"runs": [{"text": "This video is private"}]}}}}});
        assert_eq!(reason(&pr), "Video unavailable. This video is private");
        assert!(!needs_login(&pr));
        let pr = json!({"playabilityStatus": {"status": "UNPLAYABLE", "reason": "Join this channel to get access to members-only content like this video, and other exclusive perks."}});
        assert!(is_members_only(&pr) && needs_login(&pr));
    }

    #[test]
    fn subtitle_urls() {
        let pr = json!({"captions": {"playerCaptionsTracklistRenderer": {"captionTracks": [
            {"baseUrl": "https://www.youtube.com/api/timedtext?v=x&lang=de&xosf=1", "vssId": ".de-DE", "name": {"simpleText": "German"}},
            {"baseUrl": "https://www.youtube.com/api/timedtext?v=x&lang=en&kind=asr", "vssId": "a.en", "kind": "asr", "isTranslatable": true}
        ]}}});
        assert_eq!(asr_language(&pr).as_deref(), Some("en"));
        let s = subtitles(&pr);
        assert_eq!(s.keys().collect::<Vec<_>>(), ["de-DE"]);
        assert_eq!(s["de-DE"].len(), 7);
        assert_eq!(s["de-DE"][6].url, "https://www.youtube.com/api/timedtext?v=x&lang=de&fmt=vtt");
        assert_eq!(s["de-DE"][0].name.as_deref(), Some("German"));
    }
}
