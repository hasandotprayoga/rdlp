//! Vidio videos and livestreams (port of yt-dlp `VidioIE` / `VidioLiveIE`).
//!
//! Videos: API key from `www.vidio.com/auth`, metadata from
//! `api.vidio.com/videos/<id>`, HLS from `clips[0].hls_url`. The HLS master
//! (`api.vidio.com/videos/<id>/playlist.m3u8`, no key needed) is fetched
//! speculatively alongside the API key, so the whole extraction is two
//! round trips.

use crate::client::Client;
use crate::error::{Error, OrExtract, Result};
use crate::info::{Extracted, Format, Headers, Info};
use crate::utils::{Pick, parse_iso8601};
use serde_json::Value;

const KEY: &str = "Vidio";

crate::extractor!(
    IE,
    "Vidio",
    r"^https?://(?:www\.)?vidio\.com/(?P<kind>watch|embed|live)/(?P<id>\d+)(?:-(?P<display_id>[^/?#&]+))?",
    extract
);

async fn extract(c: &Client, url: &str) -> Result<Extracted> {
    let m = crate::extractor::match_url(&IE, url).or_extract(KEY, "video id")?;
    let id = m.name("id").map(|x| x.as_str().to_string()).or_extract(KEY, "video id")?;
    if m.name("kind").map(|k| k.as_str()) == Some("live") {
        return live(c, &id).await;
    }
    let guess_hls = format!("https://api.vidio.com/videos/{id}/playlist.m3u8");
    let (key, master) = tokio::join!(api_key(c), c.get_text(&guess_hls));
    let key = key?;
    let data: Value = call_api(c, &format!("https://api.vidio.com/videos/{id}"), &key).await?;
    let video = data.pointer("/videos/0").or_extract(KEY, "video data")?;

    let formats = if video.get("is_premium").and_then(Value::as_bool) == Some(true) {
        let src = premium_sources(c, &id, "videos").await?;
        crate::hls::extract_formats(c, &src, "hls", &Headers::new()).await?
    } else {
        let hls = data.str_at("/clips/0/hls_url").or_extract(KEY, "hls url")?;
        match master {
            Ok(text) if hls == guess_hls => hls_formats(&text, &hls),
            _ => hls_formats(&c.get_text(&hls).await?, &hls),
        }
    };
    if formats.is_empty() {
        return Err(Error::extract(KEY, "no video formats found"));
    }
    let mut info = video_info(&data, &id);
    info.formats = formats;
    Ok(Extracted::Video(info))
}

async fn api_key(c: &Client) -> Result<String> {
    let v: Value = c.json(c.post("https://www.vidio.com/auth").body("")).await?;
    v.str_at("/api_key").or_extract(KEY, "API key")
}

async fn call_api(c: &Client, url: &str, key: &str) -> Result<Value> {
    c.debug(&format!("GET {url}"));
    c.json(c.get(url).header("Content-Type", "application/vnd.api+json").header("X-API-KEY", key)).await
}

/// Premium (Vidio Platinum) content: only works with a subscribed session.
async fn premium_sources(c: &Client, id: &str, kind: &str) -> Result<String> {
    let url = format!("https://www.vidio.com/interactions_stream.json?video_id={id}&type={kind}");
    let s: Value = c.json(c.get(&url)).await.unwrap_or(Value::Null);
    match (s.str_at("/source"), s.str_at("/source_dash")) {
        (Some(src), _) => Ok(src),
        (None, Some(_)) => Err(Error::extract(KEY, "only a DASH source is available (not supported)")),
        _ => Err(Error::login(KEY, "This video is only available for registered users with the appropriate subscription")),
    }
}

fn video_info(data: &Value, id: &str) -> Info {
    let v = data.pointer("/videos/0").cloned().unwrap_or(Value::Null);
    let username = data.str_at("/users/0/username");
    Info {
        id: id.to_string(),
        title: v.str_at("/title").map(|t| t.trim().to_string()).unwrap_or_default(),
        description: v.str_at("/description").map(|d| d.trim().to_string()).filter(|d| !d.is_empty()),
        thumbnail: v.str_at("/image_url_medium"),
        duration: v.f64_at("/duration"),
        like_count: v.u64_at("/total_likes"),
        view_count: v.u64_at("/total_view_count"),
        comment_count: v.u64_at("/total_comments"),
        timestamp: v.str_at("/created_at").as_deref().and_then(parse_iso8601).map(|t| t as i64),
        uploader: data.str_at("/users/0/name"),
        uploader_url: username.as_ref().map(|u| format!("https://www.vidio.com/@{u}")),
        uploader_id: username,
        channel: data.str_at("/channels/0/name"),
        channel_id: data.str_at("/channels/0/id"),
        tags: v.arr_at("/tag_list").iter().filter_map(|t| t.as_str().map(String::from)).collect(),
        ..Default::default()
    }
}

/// HLS master -> formats; like yt-dlp, a variant's `NAME` (e.g. `720p`) is its format id.
fn hls_formats(text: &str, manifest_url: &str) -> Vec<Format> {
    let mut names: Vec<Option<String>> = Vec::new();
    let mut pending: Option<Option<String>> = None;
    for line in text.lines().map(str::trim) {
        if let Some(r) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending = Some(crate::hls::parse_attrs(r).into_iter().find(|(k, _)| k == "NAME").map(|(_, v)| v));
        } else if !line.is_empty() && !line.starts_with('#')
            && let Some(n) = pending.take() {
                names.push(n);
            }
    }
    let mut formats = crate::hls::formats_from_master(text, manifest_url, "hls", &Headers::new());
    // stream variants come first, in playlist order
    for (f, name) in formats.iter_mut().zip(names) {
        if let Some(n) = name.filter(|n| !n.is_empty()) {
            f.format_id = n.replace(' ', "_");
        }
    }
    formats
}

async fn live(c: &Client, id: &str) -> Result<Extracted> {
    let key = api_key(c).await?;
    let data = call_api(c, &format!("https://www.vidio.com/api/livestreamings/{id}/detail"), &key).await?;
    let meta = data.pointer("/livestreamings/0").or_extract(KEY, "livestream data")?;
    if meta.get("is_drm").and_then(Value::as_bool) == Some(true) {
        return Err(Error::extract(KEY, "this livestream is DRM protected"));
    }
    let token = || async {
        let t: Value = c.json(c.post(&format!("https://www.vidio.com/live/{id}/tokens")).body("")).await?;
        Ok::<String, Error>(t.str_at("/token").unwrap_or_default())
    };
    let mut manifests = Vec::new();
    if meta.get("is_premium").and_then(Value::as_bool) == Some(true) {
        let src = premium_sources(c, id, "livestreamings").await?;
        manifests.push(format!("{src}?{}", token().await?));
    } else {
        if let Some(u) = meta.str_at("/stream_token_url") {
            manifests.push(format!("{u}?{}", token().await?));
        }
        if let Some(u) = meta.str_at("/stream_url") {
            manifests.push(u);
        }
    }
    let mut formats = Vec::new();
    for fs in futures_util::future::join_all(manifests.iter().map(|u| async move {
        c.get_text(u).await.map(|t| hls_formats(&t, u)).unwrap_or_default()
    }))
    .await
    {
        formats.extend(fs);
    }
    if formats.is_empty() {
        return Err(Error::extract(KEY, "no stream URL for this livestream (the API returns none anonymously)"));
    }
    let username = data.str_at("/users/0/username");
    let info = Info {
        id: id.to_string(),
        title: meta.str_at("/title").unwrap_or_default(),
        is_live: Some(true),
        description: meta.str_at("/description").map(|d| d.trim().to_string()),
        thumbnail: meta.str_at("/image"),
        like_count: meta.u64_at("/like"),
        timestamp: meta.str_at("/start_time").as_deref().and_then(parse_iso8601).map(|t| t as i64),
        uploader: data.str_at("/users/0/name"),
        uploader_url: username.as_ref().map(|u| format!("https://www.vidio.com/@{u}")),
        uploader_id: username,
        formats,
        ..Default::default()
    };
    Ok(Extracted::Video(info))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn names_as_ids() {
        let m = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=700000,CODECS=\"avc1.640029,mp4a.40.2\",RESOLUTION=640x360,NAME=\"360p\"\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=1200000,RESOLUTION=1280x720\nhigh.m3u8\n";
        let fs = hls_formats(m, "https://api.vidio.com/videos/1/playlist.m3u8");
        assert_eq!(fs[0].format_id, "360p");
        assert_eq!(fs[1].format_id, "hls-1200");
        assert_eq!(fs[0].url, "https://api.vidio.com/videos/1/low.m3u8");
    }

    #[test]
    fn metadata() {
        let d = json!({"videos": [{"title": " T ", "duration": 59, "total_likes": 2, "created_at": "2022-08-04T09:32:00.189Z", "tag_list": ["a"]}],
            "users": [{"name": "N", "username": "u"}], "channels": [{"id": 5, "name": "C"}]});
        let i = video_info(&d, "1");
        assert_eq!(i.title, "T");
        assert_eq!(i.timestamp, Some(1659605520));
        assert_eq!(i.channel_id.as_deref(), Some("5"));
        assert_eq!(i.uploader_url.as_deref(), Some("https://www.vidio.com/@u"));
        let m = crate::extractor::match_url(&IE, "https://www.vidio.com/live/204-sctv").unwrap();
        assert_eq!((&m["kind"], &m["id"]), ("live", "204"));
    }
}
