//! Instagram posts, reels and IGTV (port of yt-dlp `InstagramIE`), plus all
//! reels of a profile ([`USER`]).
//!
//! Anonymous path: one POST to the web GraphQL endpoint
//! (`PolarisLoggedOutDesktopWWWPostRootContentQuery`). Instagram accepts any
//! LSD token there, so the home-page "session setup" request yt-dlp makes is
//! only done as a retry. With a `sessionid` cookie the private API
//! (`/api/v1/media/{pk}/info/`) is used instead, like yt-dlp.

use crate::client::Client;
use crate::error::{Error, Result};
use crate::extractor::facebook::{dash_duration, dash_formats, sjs_blobs, walk};
use crate::info::{Extracted, Format, Headers, Info, Playlist, Thumbnail};
use crate::utils::{Pick, search};
use serde_json::{Value, json};

const KEY: &str = "Instagram";
const BASE: &str = "https://www.instagram.com/";
const APP_ID: &str = "936619743392459";
const DOC_ID: &str = "27130156389949648";
const FRIENDLY: &str = "PolarisLoggedOutDesktopWWWPostRootContentQuery";
/// Placeholder; Instagram accepts any token.
const LSD: &str = "AVqbxe3J_YA";
const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

crate::extractor!(IE, "Instagram", r"^https?://(?:www\.)?instagram\.com/(?:[^/?#]+/)?(?:p|reels?|tv)/(?P<id>[^/?#&]+)", extract);

crate::extractor!(USER, "InstagramUser", r"^https?://(?:www\.)?instagram\.com/(?P<id>[A-Za-z0-9._]+)(?:/reels)?/?(?:[?#].*)?$", extract_user);

const USER_KEY: &str = "InstagramUser";
const REELS_DOC_ID: &str = "30218390884417269";
const REELS_FRIENDLY: &str = "PolarisLoggedOutDesktopWWWProfileReelsTabContentQuery";
/// First path segments that are site pages, not user names.
const RESERVED: &[&str] = &["p", "tv", "reel", "reels", "explore", "accounts", "stories", "direct", "about", "legal", "developer", "web", "api"];

/// Shortcode -> numeric media id (`_id_to_pk`).
pub(crate) fn id_to_pk(shortcode: &str) -> Option<u128> {
    let s = if shortcode.len() > 28 { &shortcode[..shortcode.len() - 28] } else { shortcode };
    s.bytes().try_fold(0u128, |n, b| Some(n.checked_mul(64)? + TABLE.iter().position(|&t| t == b)? as u128))
}

/// Numeric media id (`123` or `123_456`) -> shortcode (`_pk_to_id`).
pub(crate) fn pk_to_id(pk: &str) -> Option<String> {
    let mut n: u128 = pk.split('_').next()?.parse().ok()?;
    let mut out = Vec::new();
    loop {
        out.push(TABLE[(n % 64) as usize]);
        n /= 64;
        if n == 0 {
            break;
        }
    }
    out.reverse();
    String::from_utf8(out).ok()
}

async fn extract(c: &Client, url: &str) -> Result<Extracted> {
    let id = crate::extractor::match_url(&IE, url)
        .and_then(|m| m.name("id").map(|x| x.as_str().to_string()))
        .filter(|id| id != "audio")
        .ok_or_else(|| Error::extract(KEY, "unable to extract post id"))?;
    let pk = id_to_pk(&id).ok_or_else(|| Error::extract(KEY, "invalid shortcode"))?.to_string();

    if c.cookie(BASE, "sessionid").is_some() {
        let req = api_headers(c.get(&format!("{BASE}api/v1/media/{pk}/info/")));
        match c.send(req).await {
            Ok(r) if !is_login_redirect(r.url().as_str()) => {
                let v: Value = serde_json::from_slice(&r.bytes().await?)?;
                if let Some(item) = v.pointer("/items/0") {
                    return product_to_extracted(item, &id);
                }
            }
            _ => c.warn("The provided Instagram account cookies are no longer valid"),
        }
    }

    // 1) GraphQL with a placeholder LSD; 2) retry with a real one from the home page.
    let variables = json!({ "media_id": pk });
    let first = graphql(c, FRIENDLY, DOC_ID, &variables, url, LSD, None).await;
    let limited = first.is_err();
    let mut resp = first.unwrap_or(None);
    if resp.is_none() {
        c.debug("[Instagram] GraphQL refused the placeholder token; setting up a session");
        let home = c.text(navigate(c.get(BASE))).await?;
        let lsd = crate::utils::search_json(&home, r#"<script\b[^>]*\bid="__eqmc"[^>]*>"#)
            .and_then(|v| v.str_at("/l"))
            .or_else(|| search(r#"\["LSD",\[\],\{"token":"([^"]+)""#, &home));
        if let Some(lsd) = lsd {
            let csrf = c.cookie(BASE, "csrftoken");
            resp = graphql(c, FRIENDLY, DOC_ID, &variables, url, &lsd, csrf.as_deref()).await.unwrap_or(None);
        }
    }
    let mut media = media_of(&resp).cloned();

    if media.is_none() {
        // Why is it empty? (yt-dlp's get_ruling_for_content check)
        // (answers 404 + JSON for deleted posts, so read the body whatever the status)
        let req = api_headers(c.get(&format!("{BASE}api/v1/web/get_ruling_for_content/")))
            .query(&[("content_type", "MEDIA"), ("target_id", pk.as_str())]);
        let ruling: Value = match req.send().await {
            Ok(r) => serde_json::from_slice(&r.bytes().await.unwrap_or_default()).unwrap_or(Value::Null),
            Err(_) => Value::Null,
        };
        let error = [ruling.str_at("/title"), ruling.str_at("/description")].into_iter().flatten().collect::<Vec<_>>().join(": ");
        if error.contains("Restricted Video") {
            return Err(Error::login(KEY, error));
        } else if !error.is_empty() {
            return Err(Error::extract(KEY, error));
        } else if ruling.str_at("/message").is_some_and(|m| m.contains("cannot be found")) {
            return Err(Error::extract(KEY, "Media cannot be found (deleted or never existed)"));
        } else if id.len() > 28 {
            return Err(Error::login(KEY, "This content is only available for registered users who follow this account"));
        }
        // Last resort: the post page sometimes embeds the same query result.
        let r = c.send(navigate(c.get(&format!("{BASE}p/{id}/")))).await?;
        if is_login_redirect(r.url().as_str()) {
            if limited {
                return Err(Error::RateLimited { extractor: KEY });
            }
            return Err(Error::login(
                KEY,
                "The webpage request was redirected to the login page. You have exceeded the rate-limit for accessing posts anonymously",
            ));
        }
        let html = r.text().await?;
        for b in sjs_blobs(&html, "xig_polaris_media") {
            walk(&b, &mut |o| {
                if media.is_none() {
                    media = o.get("xig_polaris_media").and_then(|m| m.get("if_not_gated_logged_out")).filter(|m| m.is_object()).cloned();
                }
            });
        }
    }
    let product = media.ok_or_else(|| {
        if limited {
            Error::RateLimited { extractor: KEY }
        } else {
            Error::login(KEY, "Instagram sent an empty media response; the post may be private, age-restricted or need login")
        }
    })?;
    product_to_extracted(&product, &id)
}

/// Every reel of a profile, newest first, as link entries.
async fn extract_user(c: &Client, url: &str) -> Result<Extracted> {
    let user = crate::extractor::match_url(&USER, url)
        .and_then(|m| m.name("id").map(|x| x.as_str().to_string()))
        .filter(|u| !RESERVED.contains(&u.as_str()))
        .ok_or_else(|| Error::extract(USER_KEY, "not a profile URL"))?;
    let limit = c.options().playlist_end.unwrap_or(usize::MAX);
    let mut entries: Vec<Info> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut cursor: Option<String> = None;
    while entries.len() < limit {
        let page = match reels_page(c, &user, cursor.as_deref()).await {
            Ok(p) => p,
            Err(e) if entries.is_empty() => {
                // private accounts: only the logged-in API lists them
                if c.cookie(BASE, "sessionid").is_none() {
                    return Err(e);
                }
                c.debug(&format!("{e}; trying the logged-in API"));
                entries = private_reels(c, &user, limit).await?;
                break;
            }
            Err(e) => {
                c.warn(&format!("the reels list of {user} is incomplete, stopped after {}: {e}", entries.len()));
                break;
            }
        };
        let (items, next) = page;
        let before = entries.len();
        entries.extend(items.into_iter().filter(|i| seen.insert(i.id.clone())));
        // a page without anything new would loop forever
        if next.is_none() || entries.len() == before {
            break;
        }
        cursor = next;
    }
    entries.truncate(limit);
    if entries.is_empty() {
        return Err(Error::login(USER_KEY, format!("no reels visible for {user}; the account is private or has no reels")));
    }
    Ok(Extracted::Playlist(Playlist { id: user.clone(), title: Some(format!("Reels by {user}")), entries, ..Default::default() }))
}

/// One page (12 reels, fixed by the site) and the cursor of the next one.
async fn reels_page(c: &Client, user: &str, after: Option<&str>) -> Result<(Vec<Info>, Option<String>)> {
    let mut vars = json!({ "first": 12, "username": user });
    if let Some(a) = after {
        vars["after"] = a.into();
    }
    let referer = format!("{BASE}{user}/reels/");
    for attempt in 0..=c.options().retries.min(3) {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(1 << attempt)).await;
        }
        let Some(v) = graphql(c, REELS_FRIENDLY, REELS_DOC_ID, &vars, &referer, LSD, None).await? else { continue };
        let Some(u) = v.pointer("/data/xig_user_by_username").filter(|u| u.is_object()) else {
            return Err(Error::extract(USER_KEY, format!("user {user} not found")));
        };
        if let Some(conn) = u.get("polaris_clips_connection").filter(|x| x.is_object()) {
            return Ok(parse_reels(conn, user));
        }
    }
    Err(Error::login(USER_KEY, "Instagram did not return the reels list; the account may be private"))
}

fn parse_reels(conn: &Value, user: &str) -> (Vec<Info>, Option<String>) {
    let items = conn.arr_at("/edges").iter().filter_map(|e| reel_link(e.get("node")?, user)).collect();
    let more = conn.pointer("/page_info/has_next_page").and_then(Value::as_bool) == Some(true);
    (items, conn.str_at("/page_info/end_cursor").filter(|_| more))
}

fn reel_link(node: &Value, user: &str) -> Option<Info> {
    let code = node.str_at("/code")?;
    Some(Info {
        webpage_url: Some(format!("{BASE}reel/{code}/")),
        id: code,
        title: format!("Video by {user}"),
        channel: Some(user.to_string()),
        view_count: node.u64_at("/play_count"),
        like_count: node.u64_at("/like_count"),
        comment_count: node.u64_at("/comment_count"),
        extractor: Some("instagram".into()),
        extractor_key: Some(KEY.into()),
        link: true,
        ..Default::default()
    })
}

/// Reels list through the logged-in web API (needs a `sessionid` cookie).
async fn private_reels(c: &Client, user: &str, limit: usize) -> Result<Vec<Info>> {
    let req = api_headers(c.get(&format!("{BASE}api/v1/users/web_profile_info/"))).query(&[("username", user)]);
    let profile: Value = c.json(req).await?;
    let uid = profile.str_at("/data/user/id").ok_or_else(|| Error::extract(USER_KEY, format!("user {user} not found")))?;
    let csrf = c.cookie(BASE, "csrftoken").unwrap_or_default();
    let (mut out, mut max_id) = (Vec::new(), String::new());
    while out.len() < limit {
        let req = api_headers(c.post(&format!("{BASE}api/v1/clips/user/"))).header("X-CSRFToken", csrf.as_str()).form(&[
            ("target_user_id", uid.as_str()),
            ("page_size", "50"),
            ("max_id", max_id.as_str()),
            ("include_feed_video", "true"),
        ]);
        let v: Value = c.json(req).await?;
        out.extend(v.arr_at("/items").iter().filter_map(|i| reel_link(i.get("media")?, user)));
        match v.str_at("/paging_info/max_id") {
            Some(m) if m != max_id && v.pointer("/paging_info/more_available").and_then(Value::as_bool) == Some(true) => max_id = m,
            _ => break,
        }
    }
    Ok(out)
}

fn navigate(req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    crate::extractor::facebook::navigate(req)
}

fn api_headers(req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    req.header("X-IG-App-ID", APP_ID)
        .header("X-ASBD-ID", "359341")
        .header("X-IG-WWW-Claim", "0")
        .header("Origin", "https://www.instagram.com")
        .header("Accept", "*/*")
        .header("Sec-Fetch-Site", "same-origin")
        .header("Sec-Fetch-Mode", "cors")
        .header("Sec-Fetch-Dest", "empty")
}

fn is_login_redirect(u: &str) -> bool {
    url::Url::parse(u).is_ok_and(|u| u.path().starts_with("/accounts/login") || u.path() == "/")
}

/// The GraphQL response, or `None` when Instagram answered with HTML/an error.
/// The only `Err` is [`Error::RateLimited`]; repeating the request is useless then.
async fn graphql(c: &Client, friendly: &str, doc_id: &str, variables: &Value, referer: &str, lsd: &str, csrf: Option<&str>) -> Result<Option<Value>> {
    let variables = variables.to_string();
    let mut req = api_headers(c.post(&format!("{BASE}api/graphql")))
        .header("X-FB-Friendly-Name", friendly)
        .header("X-FB-LSD", lsd)
        .header("X-Requested-With", "XMLHttpRequest")
        .header("Referer", referer)
        .form(&[
            ("lsd", lsd),
            ("fb_api_caller_class", "RelayModern"),
            ("fb_api_req_friendly_name", friendly),
            ("server_timestamps", "true"),
            ("variables", variables.as_str()),
            ("doc_id", doc_id),
        ]);
    if let Some(t) = csrf {
        req = req.header("X-CSRFToken", t);
    }
    c.debug("POST https://www.instagram.com/api/graphql");
    match c.json::<Value>(req).await {
        Ok(v) if is_rate_limited(&v) => Err(Error::RateLimited { extractor: KEY }),
        Err(Error::Status { status: 429, .. }) => Err(Error::RateLimited { extractor: KEY }),
        Ok(v) => Ok(v.get("data").is_some().then_some(v)),
        Err(e) => {
            c.debug(&format!("[Instagram] GraphQL: {e}"));
            Ok(None)
        }
    }
}

fn is_rate_limited(v: &Value) -> bool {
    v.arr_at("/errors").iter().any(|e| e.u64_at("/code") == Some(1675004))
}

fn media_of(resp: &Option<Value>) -> Option<&Value> {
    resp.as_ref()?.pointer("/data/xig_polaris_media/if_not_gated_logged_out").filter(|m| m.is_object())
}

/// yt-dlp's `_extract_product`.
fn product_to_extracted(p: &Value, id: &str) -> Result<Extracted> {
    let username = p.str_at("/user/username");
    let base = Info {
        id: p.str_at("/code").or_else(|| p.str_at("/pk").and_then(|pk| pk_to_id(&pk))).unwrap_or_else(|| id.to_string()),
        title: p.str_at("/title").or_else(|| username.as_ref().map(|u| format!("Video by {u}"))).unwrap_or_default(),
        description: p.str_at("/caption/text"),
        channel: username.clone(),
        uploader_id: p.str_at("/user/pk"),
        uploader: p.str_at("/user/full_name"),
        uploader_url: username.as_ref().map(|u| format!("{BASE}{u}/")),
        timestamp: p.f64_at("/taken_at").map(|t| t as i64),
        view_count: p.u64_at("/view_count").or_else(|| p.u64_at("/play_count")),
        like_count: p.u64_at("/like_count"),
        comment_count: p.u64_at("/comment_count"),
        http_headers: Headers::from([("Referer".to_string(), BASE.to_string())]),
        ..Default::default()
    };

    let carousel = p.arr_at("/carousel_media");
    if !carousel.is_empty() {
        let entries: Vec<Info> = carousel
            .iter()
            .filter(|m| m.is_object())
            .filter_map(|m| {
                let mut e = base.clone();
                media_into(m, &mut e);
                e.id = m.str_at("/pk").and_then(|pk| pk_to_id(&pk)).or_else(|| m.str_at("/code")).unwrap_or_default();
                (!e.formats.is_empty()).then_some(e)
            })
            .collect();
        if entries.is_empty() {
            return Err(Error::extract(KEY, "There is no video in this post"));
        }
        return Ok(Extracted::Playlist(Playlist {
            id: base.id.clone(),
            title: username.map(|u| format!("Post by {u}")),
            entries,
            ..Default::default()
        }));
    }
    let mut info = base;
    media_into(p, &mut info);
    if info.formats.is_empty() {
        return Err(Error::extract(KEY, "There is no video in this post"));
    }
    Ok(Extracted::Video(info))
}

/// yt-dlp's `_extract_product_media`: formats, duration and thumbnails.
/// Shared with the Threads extractor (same media objects).
pub(crate) fn media_into(m: &Value, info: &mut Info) {
    let vcodec = m.str_at("/video_codec");
    let acodec = (m.get("has_audio").and_then(Value::as_bool) == Some(false)).then(|| "none".to_string());
    for (i, v) in m.arr_at("/video_versions").iter().enumerate() {
        let Some(u) = v.str_at("/url").filter(|u| u.starts_with("http")) else { continue };
        info.formats.push(Format {
            format_id: v.get("id").and_then(Value::as_str).map_or_else(|| i.to_string(), String::from),
            url: u,
            width: v.u32_at("/width"),
            height: v.u32_at("/height"),
            vcodec: vcodec.clone(),
            acodec: acodec.clone(),
            ..Default::default()
        });
    }
    let dash = m.str_at("/video_dash_manifest");
    if let Some(mpd) = &dash {
        info.formats.extend(dash_formats(mpd, Some("dash")));
    }
    info.duration = m.f64_at("/video_duration").or_else(|| dash.as_deref().and_then(dash_duration));
    info.thumbnails = m
        .arr_at("/image_versions2/candidates")
        .iter()
        .rev()
        .filter_map(|t| {
            Some(Thumbnail { url: t.str_at("/url")?, width: t.u32_at("/width"), height: t.u32_at("/height"), ..Default::default() })
        })
        .collect();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcodes() {
        assert_eq!(id_to_pk("Chunk8-jurw"), Some(2913440072144448240));
        assert_eq!(pk_to_id("2913440072144448240").as_deref(), Some("Chunk8-jurw"));
        assert_eq!(pk_to_id("4047106137409955034_25025320").as_deref(), Some("DgqNZbon6Ta"));
        assert_eq!(id_to_pk("bad!"), None);
    }

    #[test]
    fn reels_list() {
        let conn = json!({
            "edges": [{"node": {"code": "DhTF1cXBg-z", "play_count": 7}}, {"node": {"code": null}}],
            "page_info": {"end_cursor": "abc", "has_next_page": true}
        });
        let (items, next) = parse_reels(&conn, "instagram");
        assert_eq!(items.len(), 1);
        assert!(items[0].link);
        assert_eq!(items[0].webpage_url.as_deref(), Some("https://www.instagram.com/reel/DhTF1cXBg-z/"));
        assert_eq!(next.as_deref(), Some("abc"));
        let last = json!({"edges": [], "page_info": {"end_cursor": "abc", "has_next_page": false}});
        assert_eq!(parse_reels(&last, "instagram").1, None);
    }

    #[test]
    fn rate_limit() {
        let v = json!({"errors": [{"message": "Rate limit exceeded", "severity": "CRITICAL", "code": 1675004}], "extensions": {"is_final": true}});
        assert!(is_rate_limited(&v));
        assert!(!is_rate_limited(&json!({"data": {}, "errors": [{"code": 1}]})));
        assert!(!is_rate_limited(&json!({"data": {}})));
    }

    #[test]
    fn product() {
        let p = json!({
            "code": "Chunk8-jurw", "pk": "2913440072144448240", "taken_at": 1661529231,
            "user": {"username": "instagram", "full_name": "Instagram", "pk": "25025320"},
            "caption": {"text": "hi"}, "like_count": 5, "has_audio": false,
            "video_versions": [{"type": 101, "url": "https://x/a.mp4"}],
            "image_versions2": {"candidates": [{"url": "https://x/big.jpg", "width": 1080, "height": 1920}, {"url": "https://x/s.jpg", "width": 240, "height": 427}]}
        });
        let Extracted::Video(i) = product_to_extracted(&p, "Chunk8-jurw").unwrap() else { panic!() };
        assert_eq!(i.title, "Video by instagram");
        assert_eq!(i.formats[0].format_id, "0");
        assert_eq!(i.formats[0].acodec.as_deref(), Some("none")); // silent video, like yt-dlp
        assert_eq!(i.thumbnails[0].width, Some(240));
        assert_eq!(i.uploader_id.as_deref(), Some("25025320"));
    }
}
