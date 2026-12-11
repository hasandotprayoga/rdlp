//! Minimal HLS (m3u8) parsing.

use crate::client::Client;
use crate::error::Result;
use crate::info::{Format, Headers};
use crate::utils::{parse_codecs, urljoin};

/// Parse `KEY=VALUE,KEY="V,V"` attribute lists.
pub fn parse_attrs(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = s.trim();
    while !rest.is_empty() {
        let Some(eq) = rest.find('=') else { break };
        let key = rest[..eq].trim().to_string();
        rest = &rest[eq + 1..];
        let value;
        if let Some(r) = rest.strip_prefix('"') {
            let end = r.find('"').unwrap_or(r.len());
            value = r[..end].to_string();
            rest = r.get(end + 1..).unwrap_or("");
        } else {
            let end = rest.find(',').unwrap_or(rest.len());
            value = rest[..end].to_string();
            rest = &rest[end..];
        }
        rest = rest.trim_start_matches(',').trim_start();
        out.push((key, value));
    }
    out
}

fn attr<'a>(a: &'a [(String, String)], k: &str) -> Option<&'a str> {
    a.iter().find(|(key, _)| key == k).map(|(_, v)| v.as_str())
}

/// Turn a master playlist into formats. A media playlist yields one format.
/// `id_prefix` is usually `"hls"`.
pub fn formats_from_master(text: &str, manifest_url: &str, id_prefix: &str, headers: &Headers) -> Vec<Format> {
    let base = |id: String| Format {
        format_id: id,
        manifest_url: Some(manifest_url.to_string()),
        protocol: Some("m3u8_native".into()),
        ext: Some("mp4".into()),
        http_headers: headers.clone(),
        ..Default::default()
    };
    if !text.contains("#EXT-X-STREAM-INF") {
        let mut f = base(id_prefix.to_string());
        f.url = manifest_url.to_string();
        return vec![f];
    }
    let mut formats = Vec::new();
    let mut audio_groups: Vec<(String, String, Option<String>, Option<String>)> = Vec::new(); // group, uri, name, lang
    let mut video_groups: Vec<(String, Option<String>)> = Vec::new(); // group, first NAME
    let mut pending: Option<Vec<(String, String)>> = None;
    // EXT-X-MEDIA first (they may follow the variants)
    for line in text.lines().map(str::trim) {
        if let Some(r) = line.strip_prefix("#EXT-X-MEDIA:") {
            let a = parse_attrs(r);
            if attr(&a, "TYPE") == Some("VIDEO") {
                let g = attr(&a, "GROUP-ID").unwrap_or("").to_string();
                if !video_groups.iter().any(|(x, _)| *x == g) {
                    video_groups.push((g, attr(&a, "NAME").map(Into::into)));
                }
            }
            if attr(&a, "TYPE") == Some("AUDIO")
                && let Some(uri) = attr(&a, "URI") {
                    audio_groups.push((
                        attr(&a, "GROUP-ID").unwrap_or("").into(),
                        urljoin(manifest_url, uri),
                        attr(&a, "NAME").map(Into::into),
                        attr(&a, "LANGUAGE").map(Into::into),
                    ));
                }
        }
    }
    for line in text.lines().map(str::trim) {
        if let Some(r) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending = Some(parse_attrs(r));
        } else if !line.is_empty() && !line.starts_with('#') {
            let Some(a) = pending.take() else { continue };
            let bw = attr(&a, "AVERAGE-BANDWIDTH").or(attr(&a, "BANDWIDTH")).and_then(|b| b.parse::<f64>().ok());
            let tbr = bw.map(|b| b / 1000.0);
            let (w, h) = attr(&a, "RESOLUTION")
                .and_then(|r| r.split_once('x'))
                .map(|(w, h)| (w.parse().ok(), h.parse().ok()))
                .unwrap_or((None, None));
            let (mut vcodec, mut acodec) = attr(&a, "CODECS").map(parse_codecs).unwrap_or((None, None));
            let has_audio_group = attr(&a, "AUDIO").is_some_and(|g| audio_groups.iter().any(|x| x.0 == g));
            if has_audio_group && acodec.is_some() {
                // audio comes from the separate rendition
                acodec = Some("none".into());
            }
            if w.is_none() && vcodec.is_none() && attr(&a, "CODECS").is_some() {
                vcodec = Some("none".into());
            }
            // same scheme as yt-dlp: <m3u8_id>-<NAME | video group name | tbr>
            let name = attr(&a, "NAME").map(str::to_string).or_else(|| {
                let g = attr(&a, "VIDEO")?;
                Some(video_groups.iter().find(|(gid, _)| gid == g).and_then(|(_, n)| n.clone()).unwrap_or_else(|| g.to_string()))
            });
            let id = match (name, tbr) {
                (Some(n), _) => format!("{id_prefix}-{n}"),
                (None, Some(t)) => format!("{id_prefix}-{}", t as u64),
                (None, None) => format!("{id_prefix}-{}", formats.len()),
            };
            let mut f = base(id);
            f.url = urljoin(manifest_url, line);
            f.width = w;
            f.height = h;
            f.tbr = tbr;
            f.fps = attr(&a, "FRAME-RATE").and_then(|r| r.parse().ok());
            f.vcodec = vcodec;
            f.acodec = acodec;
            formats.push(f);
        }
    }
    let mut seen = std::collections::HashSet::new();
    for (group, uri, name, lang) in audio_groups {
        if !seen.insert(uri.clone()) {
            continue;
        }
        // yt-dlp: <m3u8_id>-<GROUP-ID>-<NAME>
        let id = [id_prefix, group.as_str(), name.as_deref().unwrap_or("")].iter().filter(|x| !x.is_empty()).copied().collect::<Vec<_>>().join("-");
        let mut f = base(id);
        f.url = uri;
        f.vcodec = Some("none".into());
        f.acodec = Some("mp4a".into());
        f.language = lang;
        f.ext = Some("m4a".into());
        f.format_note = name;
        formats.push(f);
    }
    formats
}

/// Fetch a manifest and return its formats.
pub async fn extract_formats(client: &Client, manifest_url: &str, id_prefix: &str, headers: &Headers) -> Result<Vec<Format>> {
    let mut req = client.get(manifest_url);
    for (k, v) in headers {
        req = req.header(k, v);
    }
    let text = client.text(req).await?;
    Ok(formats_from_master(&text, manifest_url, id_prefix, headers))
}

#[derive(Debug, Clone, Default)]
pub struct Key {
    pub uri: String,
    pub iv: Option<[u8; 16]>,
}

#[derive(Debug, Clone, Default)]
pub struct Segment {
    pub url: String,
    pub byterange: Option<(u64, u64)>, // (start, len)
    pub key: Option<Key>,
    pub seq: u64,
}

#[derive(Debug, Default)]
pub struct MediaPlaylist {
    pub init: Option<Segment>,
    pub segments: Vec<Segment>,
    pub is_fmp4: bool,
}

pub fn parse_media(text: &str, url: &str) -> std::result::Result<MediaPlaylist, String> {
    let mut pl = MediaPlaylist::default();
    let mut seq: u64 = 0;
    let mut key: Option<Key> = None;
    let mut next_br: Option<(u64, Option<u64>)> = None;
    let mut last_end: u64 = 0;
    let parse_br = |s: &str| -> Option<(u64, Option<u64>)> {
        let (len, off) = match s.split_once('@') {
            Some((l, o)) => (l, Some(o)),
            None => (s, None),
        };
        Some((len.trim().parse().ok()?, off.and_then(|o| o.trim().parse().ok())))
    };
    for line in text.lines().map(str::trim) {
        if let Some(r) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            seq = r.parse().unwrap_or(0);
        } else if let Some(r) = line.strip_prefix("#EXT-X-KEY:") {
            let a = parse_attrs(r);
            key = match attr(&a, "METHOD") {
                Some("NONE") | None => None,
                Some("AES-128") => Some(Key {
                    uri: urljoin(url, attr(&a, "URI").unwrap_or("")),
                    iv: attr(&a, "IV").and_then(parse_iv),
                }),
                Some(m) => return Err(format!("unsupported HLS encryption {m} (DRM?)")),
            };
        } else if let Some(r) = line.strip_prefix("#EXT-X-MAP:") {
            let a = parse_attrs(r);
            let br = attr(&a, "BYTERANGE").and_then(parse_br).map(|(l, o)| (o.unwrap_or(0), l));
            pl.init = Some(Segment { url: urljoin(url, attr(&a, "URI").unwrap_or("")), byterange: br, key: None, seq: 0 });
            pl.is_fmp4 = true;
        } else if let Some(r) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            next_br = parse_br(r);
        } else if !line.is_empty() && !line.starts_with('#') {
            let byterange = next_br.take().map(|(len, off)| {
                let start = off.unwrap_or(last_end);
                last_end = start + len;
                (start, len)
            });
            pl.segments.push(Segment { url: urljoin(url, line), byterange, key: key.clone(), seq });
            seq += 1;
        }
    }
    if !pl.is_fmp4 {
        pl.is_fmp4 = pl.segments.first().is_some_and(|s| {
            let p = s.url.split('?').next().unwrap_or("");
            p.ends_with(".m4s") || p.ends_with(".mp4") || p.ends_with(".m4a") || p.ends_with(".cmfv")
        });
    }
    Ok(pl)
}

fn parse_iv(s: &str) -> Option<[u8; 16]> {
    let h = s.trim_start_matches("0x").trim_start_matches("0X");
    let mut out = [0u8; 16];
    let h = format!("{h:0>32}");
    for i in 0..16 {
        out[i] = u8::from_str_radix(h.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master() {
        let m = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"English\",LANGUAGE=\"en\",URI=\"audio.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720,CODECS=\"avc1.64001f,mp4a.40.2\",AUDIO=\"a\"\nv720.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2\"\nhttps://cdn/v360.m3u8\n";
        let f = formats_from_master(m, "https://x.com/a/master.m3u8", "hls", &Headers::new());
        assert_eq!(f.len(), 3);
        assert_eq!(f[0].url, "https://x.com/a/v720.m3u8");
        assert_eq!(f[0].acodec.as_deref(), Some("none"));
        assert_eq!(f[1].height, Some(360));
        assert!(!f[2].has_video());
    }

    #[test]
    fn media() {
        let m = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:5\n#EXT-X-KEY:METHOD=AES-128,URI=\"k.bin\"\n#EXTINF:4,\ns1.ts\n#EXTINF:4,\ns2.ts\n";
        let p = parse_media(m, "https://x.com/a/p.m3u8").unwrap();
        assert_eq!(p.segments.len(), 2);
        assert_eq!(p.segments[1].seq, 6);
        assert_eq!(p.segments[0].key.as_ref().unwrap().uri, "https://x.com/a/k.bin");
    }
}
