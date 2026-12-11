//! Threads posts (`threads.com` / `threads.net`). yt-dlp has no Threads
//! extractor; this one reads the post page's Relay prefetch JSON (one request,
//! no login): the post object carries Instagram-style `video_versions` and an
//! inline DASH manifest, so the Instagram media parser is reused.

use crate::client::Client;
use crate::error::{Error, Result};
use crate::extractor::facebook::{navigate, sjs_blobs};
use crate::extractor::instagram::{media_into, pk_to_id};
use crate::info::{Extracted, Headers, Info, Playlist};
use crate::utils::{Pick, title_from_text};
use serde_json::Value;

const KEY: &str = "Threads";

crate::extractor!(IE, "Threads", r"^https?://(?:www\.)?threads\.(?:net|com)/@[^/?#]+/post/(?P<id>[^/?#&]+)", extract);

async fn extract(c: &Client, url: &str) -> Result<Extracted> {
    let m = crate::extractor::match_url(&IE, url).ok_or_else(|| Error::extract(KEY, "unable to extract post id"))?;
    let id = m.name("id").map(|x| x.as_str().to_string()).unwrap_or_default();
    let page = format!("https://www.threads.com/{}/post/{id}", url.split('/').find(|s| s.starts_with('@')).unwrap_or("@_"));
    c.debug(&format!("GET {page}"));
    let resp = c.send(navigate(c.get(&page))).await?;
    if url::Url::parse(resp.url().as_str()).is_ok_and(|u| u.path().starts_with("/login")) {
        return Err(Error::login(KEY, "Threads redirected to the login page"));
    }
    let html = resp.text().await?;
    let blobs = sjs_blobs(&html, &format!("\"code\":\"{id}\""));
    let post = find_post(&blobs, &id).ok_or_else(|| {
        Error::extract(KEY, "post data not found (deleted, private, or Threads now requires login for it)")
    })?;
    post_to_extracted(post, &id)
}

/// The post object (`code == id` with media fields); the richest match wins.
fn find_post<'a>(blobs: &'a [Value], id: &str) -> Option<&'a Value> {
    let size = |v: &Value| v.as_object().map_or(0, |o| o.len());
    let mut best: Option<&'a Value> = None;
    for b in blobs {
        walk_values(b, &mut |v| {
            let Some(o) = v.as_object() else { return };
            if o.get("code").and_then(Value::as_str) == Some(id)
                && (o.contains_key("video_versions") || o.contains_key("carousel_media"))
                && best.is_none_or(|b| o.len() > size(b))
            {
                best = Some(v);
            }
        });
    }
    best
}

fn walk_values<'a>(v: &'a Value, f: &mut impl FnMut(&'a Value)) {
    f(v);
    match v {
        Value::Object(o) => o.values().for_each(|x| walk_values(x, f)),
        Value::Array(a) => a.iter().for_each(|x| walk_values(x, f)),
        _ => {}
    }
}

fn has_video(m: &Value) -> bool {
    !m.arr_at("/video_versions").is_empty() || m.str_at("/video_dash_manifest").is_some()
}

fn post_to_extracted(p: &Value, id: &str) -> Result<Extracted> {
    let username = p.str_at("/user/username");
    let uploader = p.str_at("/user/full_name").or_else(|| username.clone());
    let text = p.str_at("/caption/text").or_else(|| {
        let s: String = p.arr_at("/text_post_app_info/text_fragments/fragments").iter().filter_map(|f| f.str_at("/plaintext")).collect();
        Some(s).filter(|s| !s.trim().is_empty())
    });
    let fallback = format!("Threads post by {}", username.as_deref().unwrap_or(id));
    let title = match (&uploader, &text) {
        (Some(u), Some(t)) => format!("{u} - {}", title_from_text(t, "")),
        _ => fallback.clone(),
    };
    let base = Info {
        id: id.to_string(),
        title,
        description: text,
        uploader,
        uploader_id: p.str_at("/user/pk").or_else(|| p.str_at("/user/id")),
        uploader_url: username.as_ref().map(|u| format!("https://www.threads.com/@{u}")),
        channel: username.clone(),
        timestamp: p.f64_at("/taken_at").map(|t| t as i64),
        like_count: p.u64_at("/like_count"),
        comment_count: p.u64_at("/text_post_app_info/direct_reply_count"),
        repost_count: p.u64_at("/text_post_app_info/repost_count"),
        webpage_url: Some(format!("https://www.threads.com/@{}/post/{id}", username.as_deref().unwrap_or("_"))),
        http_headers: Headers::from([("Referer".to_string(), "https://www.threads.com/".to_string())]),
        ..Default::default()
    };

    // media of the post itself, else of a reposted / quoted post
    let candidates = [
        Some(p),
        p.pointer("/text_post_app_info/share_info/reposted_post"),
        p.pointer("/text_post_app_info/share_info/quoted_post"),
    ];
    for media in candidates.into_iter().flatten().filter(|m| m.is_object()) {
        let videos: Vec<&Value> = if media.arr_at("/carousel_media").is_empty() {
            vec![media].into_iter().filter(|m| has_video(m)).collect()
        } else {
            media.arr_at("/carousel_media").iter().filter(|m| has_video(m)).collect()
        };
        match videos.len() {
            0 => continue,
            1 => {
                let mut info = base;
                media_into(videos[0], &mut info);
                return Ok(Extracted::Video(info));
            }
            n => {
                let entries = videos
                    .iter()
                    .enumerate()
                    .map(|(i, m)| {
                        let mut e = base.clone();
                        media_into(m, &mut e);
                        e.id = m.str_at("/pk").and_then(|pk| pk_to_id(&pk)).unwrap_or_else(|| format!("{id}-{}", i + 1));
                        e.title = format!("{} ({}/{n})", base.title, i + 1);
                        e
                    })
                    .collect();
                return Ok(Extracted::Playlist(Playlist {
                    id: id.to_string(),
                    title: Some(base.title.clone()),
                    entries,
                    webpage_url: base.webpage_url.clone(),
                    ..Default::default()
                }));
            }
        }
    }
    Err(Error::extract(KEY, "There is no video in this post"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn post(carousel: Value) -> Value {
        json!({
            "code": "DgvEnVpkTr2", "pk": "4048474885520964342", "taken_at": 1796835857, "like_count": 303,
            "user": {"username": "instagram", "full_name": "Instagram", "pk": "63404918397"},
            "caption": {"text": "wait… turn your phone upside down\n\n@mark_pnw"},
            "text_post_app_info": {"direct_reply_count": 22, "repost_count": 15},
            "video_versions": [{"type": 101, "url": "https://x/v.mp4", "width": 720, "height": 1280}],
            "carousel_media": carousel,
        })
    }

    #[test]
    fn single() {
        let blobs = vec![json!({"x": [{"data": {"media": post(Value::Null)}}]})];
        let p = find_post(&blobs, "DgvEnVpkTr2").unwrap();
        let Extracted::Video(i) = post_to_extracted(p, "DgvEnVpkTr2").unwrap() else { panic!() };
        assert_eq!(i.title, "Instagram - wait… turn your phone upside down");
        assert_eq!((i.comment_count, i.repost_count, i.like_count), (Some(22), Some(15), Some(303)));
        assert_eq!(i.formats[0].height, Some(1280));
    }

    #[test]
    fn carousel() {
        let v = |pk: &str| json!({"pk": pk, "video_versions": [{"type": 101, "url": "https://x/a.mp4"}]});
        let p = post(json!([v("4047106137409955034"), {"pk": "1", "image_versions2": {}}, v("4047106155763091574")]));
        let Extracted::Playlist(pl) = post_to_extracted(&p, "DgvEnVpkTr2").unwrap() else { panic!() };
        assert_eq!(pl.entries.len(), 2);
        assert_eq!(pl.entries[0].id, "DgqNZbon6Ta");
        assert_eq!(pl.entries[1].id, "DgqNZsujkh2");
    }
}
