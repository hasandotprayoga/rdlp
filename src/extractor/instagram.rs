//! Instagram posts, reels and IGTV (port of yt-dlp `InstagramIE`).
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
const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

crate::extractor!(IE, "Instagram", r"^https?://(?:www\.)?instagram\.com/(?:[^/?#]+/)?(?:p|reels?|tv)/(?P<id>[^/?#&]+)", extract);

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
    let mut resp = graphql(c, &pk, url, "AVqbxe3J_YA", None).await;
    if resp.is_none() {
        c.debug("[Instagram] GraphQL refused the placeholder token; setting up a session");
        let home = c.text(navigate(c.get(BASE))).await?;
        let lsd = crate::utils::search_json(&home, r#"<script\b[^>]*\bid="__eqmc"[^>]*>"#)
            .and_then(|v| v.str_at("/l"))
            .or_else(|| search(r#"\["LSD",\[\],\{"token":"([^"]+)""#, &home));
        if let Some(lsd) = lsd {
            let csrf = c.cookie(BASE, "csrftoken");
            resp = graphql(c, &pk, url, &lsd, csrf.as_deref()).await;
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
        Error::login(KEY, "Instagram sent an empty media response; the post may be private, age-restricted or need login")
    })?;
    product_to_extracted(&product, &id)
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
async fn graphql(c: &Client, pk: &str, referer: &str, lsd: &str, csrf: Option<&str>) -> Option<Value> {
    let variables = json!({ "media_id": pk }).to_string();
    let mut req = api_headers(c.post(&format!("{BASE}api/graphql")))
        .header("X-FB-Friendly-Name", FRIENDLY)
        .header("X-FB-LSD", lsd)
        .header("X-Requested-With", "XMLHttpRequest")
        .header("Referer", referer)
        .form(&[
            ("lsd", lsd),
            ("fb_api_caller_class", "RelayModern"),
            ("fb_api_req_friendly_name", FRIENDLY),
            ("server_timestamps", "true"),
            ("variables", variables.as_str()),
            ("doc_id", DOC_ID),
        ]);
    if let Some(t) = csrf {
        req = req.header("X-CSRFToken", t);
    }
    c.debug("POST https://www.instagram.com/api/graphql");
    match c.json::<Value>(req).await {
        Ok(v) if v.get("data").is_some() => Some(v),
        Ok(_) => None,
        Err(e) => {
            c.debug(&format!("[Instagram] GraphQL: {e}"));
            None
        }
    }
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
