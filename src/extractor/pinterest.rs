//! Pinterest pins (port of yt-dlp `PinterestIE`).

use crate::client::Client;
use crate::error::{Error, OrExtract, Result};
use crate::info::{Extracted, Format, Headers, Info, Thumbnail};
use crate::utils::{Pick, determine_ext, unified_timestamp};
use serde_json::{Value, json};

const KEY: &str = "Pinterest";

crate::extractor!(
    IE,
    "Pinterest",
    r"^https?://(?:(?:[\w-]+\.)?pinterest\.[\w.]+/pin/(?:[\w-]+--)?(?P<id>\d+)|pin\.it/[\w]+)",
    extract
);

async fn extract(c: &Client, url: &str) -> Result<Extracted> {
    let id = match crate::extractor::match_url(&IE, url).and_then(|m| m.name("id").map(|x| x.as_str().to_string())) {
        Some(id) => id,
        None => {
            // pin.it short link: follow the redirect
            let resp = c.send(c.get(url)).await?;
            let final_url = resp.url().to_string();
            crate::utils::search(r"/pin/(?:[\w-]+--)?(\d+)", &final_url).or_extract(KEY, "pin id from short link")?
        }
    };
    let data = json!({"options": {"field_set_key": "unauth_react_main_pin", "id": id}}).to_string();
    let resp: Value = c
        .json(
            c.get("https://www.pinterest.com/resource/PinResource/get/")
                .query(&[("data", data.as_str())])
                .header("X-Pinterest-PWS-Handler", "www/[username].js"),
        )
        .await?;
    let pin = resp.pointer("/resource_response/data").filter(|v| v.is_object()).or_extract(KEY, "pin data")?;
    Ok(Extracted::Video(pin_to_info(c, pin, &id).await?))
}

async fn pin_to_info(c: &Client, d: &Value, id: &str) -> Result<Info> {
    let mut info = Info {
        id: id.to_string(),
        title: d.str_at("/title").or_else(|| d.str_at("/grid_title")).map(|s| s.trim().to_string()).unwrap_or_default(),
        description: d.str_at("/seo_description").or_else(|| d.str_at("/description")),
        timestamp: d.str_at("/created_at").as_deref().and_then(unified_timestamp).map(|t| t as i64),
        uploader: d.str_at("/closeup_attribution/full_name"),
        uploader_id: d.str_at("/closeup_attribution/id"),
        repost_count: d.u64_at("/repin_count"),
        comment_count: d.u64_at("/comment_count"),
        tags: d.arr_at("/hashtags").iter().filter_map(|t| t.as_str().map(String::from)).collect(),
        webpage_url: Some(format!("https://www.pinterest.com/pin/{id}/")),
        ..Default::default()
    };
    if let Some(images) = d.get("images").and_then(Value::as_object) {
        for (_, t) in images {
            if let Some(u) = t.str_at("/url") {
                info.thumbnails.push(Thumbnail { url: u, width: t.u32_at("/width"), height: t.u32_at("/height"), ..Default::default() });
            }
        }
    }

    // video_list lives either in videos or in story pin blocks
    let mut list = d.pointer("/videos/video_list").cloned();
    if list.is_none() {
        for page in d.arr_at("/story_pin_data/pages") {
            for block in page.arr_at("/blocks") {
                if let Some(v) = block.pointer("/video/video_list") {
                    list = Some(v.clone());
                    break;
                }
            }
            if list.is_some() {
                break;
            }
        }
    }
    let list = list.and_then(|v| v.as_object().cloned()).ok_or_else(|| Error::extract(KEY, "this pin has no video"))?;

    let mut seen = std::collections::HashSet::new();
    for (format_id, f) in &list {
        let Some(u) = f.str_at("/url") else { continue };
        if !seen.insert(u.clone()) {
            continue;
        }
        if let Some(ms) = f.f64_at("/duration") {
            info.duration = Some(ms / 1000.0);
        }
        if format_id.to_lowercase().contains("hls") || determine_ext(&u).as_deref() == Some("m3u8") {
            match crate::hls::extract_formats(c, &u, format_id, &Headers::new()).await {
                Ok(fs) => info.formats.extend(fs),
                Err(e) => c.debug(&format!("[{KEY}] HLS {format_id}: {e}")),
            }
        } else {
            info.formats.push(Format {
                format_id: format_id.clone(),
                url: u,
                width: f.u32_at("/width"),
                height: f.u32_at("/height"),
                ..Default::default()
            });
        }
    }
    if info.formats.is_empty() {
        return Err(Error::extract(KEY, "no video formats"));
    }
    Ok(info)
}
