//! Data model. Field names follow yt-dlp's info-dict JSON so that output from
//! `rdlp -J` and `yt-dlp -J` can be compared (and parsed) interchangeably.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub type Headers = BTreeMap<String, String>;

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Fragment {
    pub url: Option<String>,
    pub path: Option<String>,
    pub duration: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Format {
    pub format_id: String,
    pub url: String,
    pub manifest_url: Option<String>,
    pub ext: Option<String>,
    /// `https`, `m3u8_native`, `http_dash_segments`
    pub protocol: Option<String>,
    #[serde(deserialize_with = "lenient::opt_u32")]
    pub width: Option<u32>,
    #[serde(deserialize_with = "lenient::opt_u32")]
    pub height: Option<u32>,
    pub fps: Option<f64>,
    /// `"none"` means the stream has no video.
    pub vcodec: Option<String>,
    /// `"none"` means the stream has no audio.
    pub acodec: Option<String>,
    pub tbr: Option<f64>,
    pub vbr: Option<f64>,
    pub abr: Option<f64>,
    #[serde(deserialize_with = "lenient::opt_u32")]
    pub asr: Option<u32>,
    #[serde(deserialize_with = "lenient::opt_u32")]
    pub audio_channels: Option<u32>,
    #[serde(deserialize_with = "lenient::opt_u64")]
    pub filesize: Option<u64>,
    #[serde(deserialize_with = "lenient::opt_u64")]
    pub filesize_approx: Option<u64>,
    pub format_note: Option<String>,
    pub language: Option<String>,
    pub dynamic_range: Option<String>,
    /// Higher is better. Overrides every other sort field.
    pub quality: Option<f64>,
    #[serde(deserialize_with = "lenient::opt_i64")]
    pub preference: Option<i64>,
    pub http_headers: Headers,
    /// Unix time before which the URL is not yet valid (YouTube pre-roll ads).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fragment_base_url: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fragments: Vec<Fragment>,
}

impl Format {
    pub fn has_video(&self) -> bool {
        self.vcodec.as_deref() != Some("none")
    }
    pub fn has_audio(&self) -> bool {
        self.acodec.as_deref() != Some("none")
    }
    pub fn is_hls(&self) -> bool {
        self.protocol.as_deref().is_some_and(|p| p.starts_with("m3u8"))
    }
    pub fn is_fragmented(&self) -> bool {
        !self.fragments.is_empty()
    }
    pub fn ext(&self) -> &str {
        self.ext.as_deref().unwrap_or("mp4")
    }
    /// e.g. `1920x1080`, `audio only`.
    pub fn resolution(&self) -> String {
        match (self.width, self.height) {
            _ if !self.has_video() => "audio only".into(),
            (Some(w), Some(h)) => format!("{w}x{h}"),
            (None, Some(h)) => format!("{h}p"),
            _ => "unknown".into(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Thumbnail {
    pub url: String,
    pub id: Option<String>,
    #[serde(deserialize_with = "lenient::opt_u32")]
    pub width: Option<u32>,
    #[serde(deserialize_with = "lenient::opt_u32")]
    pub height: Option<u32>,
    #[serde(deserialize_with = "lenient::opt_i64")]
    pub preference: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Subtitle {
    pub url: String,
    pub ext: Option<String>,
    pub name: Option<String>,
}

/// One downloadable media item (a video, a reel, a short ...).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Info {
    pub id: String,
    pub title: String,
    pub formats: Vec<Format>,
    pub description: Option<String>,
    pub uploader: Option<String>,
    pub uploader_id: Option<String>,
    pub uploader_url: Option<String>,
    pub channel: Option<String>,
    pub channel_id: Option<String>,
    pub channel_url: Option<String>,
    #[serde(deserialize_with = "lenient::opt_i64")]
    pub timestamp: Option<i64>,
    /// `YYYYMMDD`
    pub upload_date: Option<String>,
    pub duration: Option<f64>,
    #[serde(deserialize_with = "lenient::opt_u64")]
    pub view_count: Option<u64>,
    #[serde(deserialize_with = "lenient::opt_u64")]
    pub like_count: Option<u64>,
    #[serde(deserialize_with = "lenient::opt_u64")]
    pub comment_count: Option<u64>,
    #[serde(deserialize_with = "lenient::opt_u64")]
    pub repost_count: Option<u64>,
    pub thumbnail: Option<String>,
    pub thumbnails: Vec<Thumbnail>,
    pub tags: Vec<String>,
    #[serde(deserialize_with = "lenient::opt_u32")]
    pub age_limit: Option<u32>,
    pub is_live: Option<bool>,
    pub webpage_url: Option<String>,
    pub extractor: Option<String>,
    pub extractor_key: Option<String>,
    pub subtitles: BTreeMap<String, Vec<Subtitle>>,
    /// Headers needed for every format of this item (merged into each format).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub http_headers: Headers,
    /// Set by format selection.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub requested_formats: Vec<Format>,
    /// Other yt-dlp fields (`track`, `artists`, `album`, `save_count`, ...).
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
    /// True when this item came from the yt-dlp fallback.
    #[serde(skip_serializing_if = "is_false")]
    pub via_ytdlp: bool,
    /// Entry of a profile listing: only `webpage_url` and basic metadata are
    /// set. Get the formats with [`Client::resolve`](crate::Client::resolve).
    #[serde(skip)]
    pub link: bool,
}

/// A multi-item result (carousel post, thread with several videos, playlist).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Playlist {
    pub id: String,
    pub title: Option<String>,
    pub entries: Vec<Info>,
    pub webpage_url: Option<String>,
    pub extractor: Option<String>,
    pub extractor_key: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "_type", rename_all = "lowercase")]
pub enum Extracted {
    Video(Info),
    Playlist(Playlist),
}

impl Extracted {
    /// Flatten into the list of media items.
    pub fn into_entries(self) -> Vec<Info> {
        match self {
            Extracted::Video(i) => vec![i],
            Extracted::Playlist(p) => p.entries,
        }
    }

    /// Parse yt-dlp `-J` output.
    pub fn from_ytdlp_json(v: Value) -> crate::Result<Self> {
        if v.get("_type").and_then(Value::as_str) == Some("playlist") {
            let mut p: Playlist = serde_json::from_value(v)?;
            for e in &mut p.entries {
                e.via_ytdlp = true;
                e.finalize();
            }
            Ok(Extracted::Playlist(p))
        } else {
            let direct = v.get("formats").is_none_or(Value::is_null);
            let mut info: Info = serde_json::from_value(v.clone())?;
            if direct {
                // Single-format result: yt-dlp puts url/ext at top level.
                let f: Format = serde_json::from_value(v)?;
                if !f.url.is_empty() {
                    info.formats = vec![f];
                }
            }
            info.via_ytdlp = true;
            info.finalize();
            Ok(Extracted::Video(info))
        }
    }

    pub(crate) fn finalize(&mut self, extractor: &str, url: &str) {
        let fix = |i: &mut Info| {
            i.extractor.get_or_insert_with(|| extractor.to_lowercase());
            i.extractor_key.get_or_insert_with(|| extractor.to_string());
            i.webpage_url.get_or_insert_with(|| url.to_string());
            i.finalize();
        };
        match self {
            Extracted::Video(i) => fix(i),
            Extracted::Playlist(p) => {
                p.extractor.get_or_insert_with(|| extractor.to_lowercase());
                p.extractor_key.get_or_insert_with(|| extractor.to_string());
                p.webpage_url.get_or_insert_with(|| url.to_string());
                for e in &mut p.entries {
                    e.webpage_url.get_or_insert_with(|| url.to_string());
                    e.extractor.get_or_insert_with(|| extractor.to_lowercase());
                    e.extractor_key.get_or_insert_with(|| extractor.to_string());
                    e.finalize();
                }
            }
        }
    }
}

impl Info {
    /// Fill derived fields and sort formats worst -> best (like yt-dlp).
    pub fn finalize(&mut self) {
        if self.upload_date.is_none()
            && let Some(ts) = self.timestamp {
                self.upload_date = Some(crate::utils::ymd_from_timestamp(ts));
            }
        if self.thumbnail.is_none() {
            self.thumbnail = self
                .thumbnails
                .iter()
                .max_by_key(|t| (t.preference.unwrap_or(0), t.width.unwrap_or(0)))
                .map(|t| t.url.clone());
        }
        for f in &mut self.formats {
            for (k, v) in &self.http_headers {
                f.http_headers.entry(k.clone()).or_insert_with(|| v.clone());
            }
            if f.ext.is_none() {
                f.ext = Some(if f.is_hls() {
                    "mp4".into()
                } else {
                    crate::utils::determine_ext(&f.url).unwrap_or_else(|| "mp4".into())
                });
            }
            if f.protocol.is_none() {
                f.protocol = Some(if f.url.starts_with("http://") { "http" } else { "https" }.into());
            }
            if f.format_id.is_empty() {
                f.format_id = f.height.map(|h| format!("{h}p")).unwrap_or_else(|| "0".into());
            }
        }
        crate::format::sort_formats(&mut self.formats);
        dedup_format_ids(&mut self.formats);
    }
}

fn dedup_format_ids(formats: &mut [Format]) {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for f in formats.iter_mut() {
        let n = seen.entry(f.format_id.clone()).or_insert(0);
        if *n > 0 {
            f.format_id = format!("{}-{}", f.format_id, n);
        }
        *n += 1;
    }
}

/// Accept ints, floats, numeric strings and null for integer fields
/// (yt-dlp JSON is not always consistent).
mod lenient {
    use serde::{Deserialize, Deserializer};
    use serde_json::Value;

    fn num<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
        Ok(crate::utils::num(&Value::deserialize(d)?))
    }
    pub fn opt_u64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
        Ok(num(d)?.filter(|n| *n >= 0.0).map(|n| n as u64))
    }
    pub fn opt_u32<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
        Ok(num(d)?.filter(|n| *n >= 0.0 && *n <= u32::MAX as f64).map(|n| n as u32))
    }
    pub fn opt_i64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
        Ok(num(d)?.map(|n| n as i64))
    }
}
