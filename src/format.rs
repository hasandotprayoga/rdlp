//! Format sorting and the `-f` selector language (the commonly used subset of
//! yt-dlp's syntax).
//!
//! Supported: `best`/`b`, `worst`/`w`, `bestvideo`/`bv`, `bestaudio`/`ba`,
//! `wv`, `wa`, the `*` suffix (`bv*`, `ba*`, `b*`), extensions (`mp4`, `m4a`,
//! `webm`, ...), literal format ids, merges with `+`, fallbacks with `/` and
//! filters such as `[height<=1080]`, `[ext=mp4]`, `[vcodec^=avc]`,
//! `[filesize<50M]`, `[fps>30]`, `[acodec!=none]`, `[height<=?720]`.

use crate::error::{Error, Result};
use crate::info::Format;
use std::cmp::Ordering;

fn vcodec_rank(c: Option<&str>) -> i32 {
    let c = c.unwrap_or("").to_ascii_lowercase();
    if c.starts_with("av01") || c.starts_with("av1") {
        7
    } else if c.starts_with("vp09.02") || c.starts_with("vp9.2") {
        6
    } else if c.starts_with("vp9") || c.starts_with("vp09") {
        5
    } else if c.starts_with("hev") || c.starts_with("hvc") || c.starts_with("h265") {
        4
    } else if c.starts_with("avc") || c.starts_with("h264") {
        3
    } else if c.starts_with("vp8") {
        2
    } else if c.is_empty() || c == "none" {
        0
    } else {
        1
    }
}

fn acodec_rank(c: Option<&str>) -> i32 {
    let c = c.unwrap_or("").to_ascii_lowercase();
    match () {
        _ if c.starts_with("flac") => 10,
        _ if c.starts_with("alac") => 9,
        _ if c.starts_with("opus") => 8,
        _ if c.starts_with("vorbis") => 7,
        _ if c.starts_with("aac") || c.starts_with("mp4a") => 6,
        _ if c.starts_with("mp3") => 5,
        _ if c.starts_with("ec-3") || c.starts_with("eac3") || c.starts_with("ac-3") => 4,
        _ if c.is_empty() || c == "none" => 0,
        _ => 1,
    }
}

fn f(o: Option<f64>) -> f64 {
    o.unwrap_or(-1.0)
}

/// Compare by quality, yt-dlp default order:
/// quality, res, fps, vcodec, channels, acodec, size, bitrate, asr.
pub fn compare(a: &Format, b: &Format) -> Ordering {
    let key = |x: &Format| {
        [
            x.preference.map(|p| p as f64).unwrap_or(0.0),
            f(x.quality),
            x.height.map(f64::from).unwrap_or(-1.0),
            x.width.map(f64::from).unwrap_or(-1.0),
            f(x.fps),
            f64::from(vcodec_rank(x.vcodec.as_deref())),
            x.audio_channels.map(f64::from).unwrap_or(-1.0),
            f64::from(acodec_rank(x.acodec.as_deref())),
            x.filesize.or(x.filesize_approx).map(|n| n as f64).unwrap_or(-1.0),
            x.tbr.or_else(|| Some(x.vbr? + x.abr.unwrap_or(0.0))).or(x.abr).unwrap_or(-1.0),
            x.asr.map(f64::from).unwrap_or(-1.0),
            // prefer direct https over manifests when otherwise equal
            if x.is_hls() || x.is_fragmented() { 0.0 } else { 1.0 },
        ]
    };
    let (ka, kb) = (key(a), key(b));
    ka.iter().zip(kb.iter()).map(|(x, y)| x.partial_cmp(y).unwrap_or(Ordering::Equal)).find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
}

/// Sort worst -> best.
pub fn sort_formats(formats: &mut [Format]) {
    formats.sort_by(compare);
}

// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Atom {
    Best { video: Kind, worst: bool },
    Ext(String),
    Id(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    /// `b`: must contain video and audio
    Combined,
    /// `b*`: anything
    Any,
    /// `bv`: video only
    VideoOnly,
    /// `bv*`: has video
    HasVideo,
    /// `ba`: audio only
    AudioOnly,
    /// `ba*`: has audio
    HasAudio,
}

#[derive(Debug, Clone)]
struct Filter {
    key: String,
    op: String,
    value: String,
    optional: bool,
    negate: bool,
}

#[derive(Debug, Clone)]
struct Item {
    atom: Atom,
    filters: Vec<Filter>,
}

/// One alternative: a single item or a `+` merge of items.
type Alt = Vec<Item>;

fn parse(spec: &str) -> Result<Vec<Alt>> {
    let bad = || Error::FormatNotAvailable(format!("invalid format spec: {spec}"));
    let mut alts = Vec::new();
    for alt in split_top(spec, '/') {
        let mut items = Vec::new();
        for item in split_top(alt.trim(), '+') {
            let item = item.trim();
            let (head, rest) = match item.find('[') {
                Some(i) => (&item[..i], &item[i..]),
                None => (item, ""),
            };
            let atom = parse_atom(head.trim());
            let mut filters = Vec::new();
            let mut r = rest;
            while let Some(stripped) = r.strip_prefix('[') {
                let end = stripped.find(']').ok_or_else(bad)?;
                filters.push(parse_filter(&stripped[..end]).ok_or_else(bad)?);
                r = &stripped[end + 1..];
            }
            if !r.trim().is_empty() {
                return Err(bad());
            }
            items.push(Item { atom, filters });
        }
        if items.is_empty() {
            return Err(bad());
        }
        alts.push(items);
    }
    Ok(alts)
}

fn split_top(s: &str, sep: char) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut depth, mut start) = (0, 0);
    for (i, c) in s.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => depth -= 1,
            _ if c == sep && depth == 0 => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

fn parse_atom(s: &str) -> Atom {
    let (base, star) = match s.strip_suffix('*') {
        Some(b) => (b, true),
        None => (s, false),
    };
    let best = |video: Kind, worst: bool| Atom::Best { video, worst };
    match base {
        "" | "b" | "best" => best(if star { Kind::Any } else { Kind::Combined }, false),
        "w" | "worst" => best(if star { Kind::Any } else { Kind::Combined }, true),
        "bv" | "bestvideo" => best(if star { Kind::HasVideo } else { Kind::VideoOnly }, false),
        "wv" | "worstvideo" => best(if star { Kind::HasVideo } else { Kind::VideoOnly }, true),
        "ba" | "bestaudio" => best(if star { Kind::HasAudio } else { Kind::AudioOnly }, false),
        "wa" | "worstaudio" => best(if star { Kind::HasAudio } else { Kind::AudioOnly }, true),
        "mp4" | "webm" | "m4a" | "mp3" | "flv" | "3gp" | "ogg" | "wav" | "aac" | "mov" | "mkv" => Atom::Ext(base.into()),
        _ => Atom::Id(s.into()),
    }
}

fn parse_filter(s: &str) -> Option<Filter> {
    let s = s.trim();
    let (negate, s) = match s.strip_prefix('!') {
        Some(r) => (true, r),
        None => (false, s),
    };
    let ops = ["<=", ">=", "!=", "^=", "$=", "*=", "=", "<", ">"];
    for op in ops {
        if let Some(i) = s.find(op) {
            let key = s[..i].trim().to_string();
            let mut value = s[i + op.len()..].trim();
            let optional = value.starts_with('?');
            if optional {
                value = &value[1..];
            }
            let (op, negate) = match op {
                "!=" => ("=", !negate),
                o => (o, negate),
            };
            return Some(Filter { key, op: op.into(), value: value.trim().into(), optional, negate });
        }
    }
    None
}

fn parse_num(v: &str) -> Option<f64> {
    let v = v.trim();
    let (num, mult) = match v.chars().last()? {
        'k' | 'K' => (&v[..v.len() - 1], 1e3),
        'm' | 'M' => (&v[..v.len() - 1], 1e6),
        'g' | 'G' => (&v[..v.len() - 1], 1e9),
        _ => (v.trim_end_matches(['B', 'b', 'i']), 1.0),
    };
    let num = num.trim_end_matches(['i', 'I']);
    num.parse::<f64>().ok().map(|n| n * mult)
}

fn field(f: &Format, key: &str) -> Option<String> {
    Some(match key {
        "ext" => f.ext().to_string(),
        "vcodec" => f.vcodec.clone()?,
        "acodec" => f.acodec.clone()?,
        "protocol" => f.protocol.clone()?,
        "format_id" | "id" => f.format_id.clone(),
        "format_note" => f.format_note.clone()?,
        "language" => f.language.clone()?,
        "dynamic_range" => f.dynamic_range.clone()?,
        "height" => f.height?.to_string(),
        "width" => f.width?.to_string(),
        "fps" => f.fps?.to_string(),
        "tbr" => f.tbr?.to_string(),
        "vbr" => f.vbr?.to_string(),
        "abr" => f.abr?.to_string(),
        "asr" => f.asr?.to_string(),
        "filesize" => f.filesize?.to_string(),
        "filesize_approx" => f.filesize.or(f.filesize_approx)?.to_string(),
        "res" => f.height.min(f.width).or(f.height)?.to_string(),
        _ => return None,
    })
}

fn check(f: &Format, flt: &Filter) -> bool {
    let Some(actual) = field(f, &flt.key) else {
        return flt.optional;
    };
    let ok = match flt.op.as_str() {
        "=" => actual == flt.value,
        "^=" => actual.starts_with(&flt.value),
        "$=" => actual.ends_with(&flt.value),
        "*=" => actual.contains(&flt.value),
        op => match (actual.parse::<f64>().ok(), parse_num(&flt.value)) {
            (Some(a), Some(b)) => match op {
                "<" => a < b,
                "<=" => a <= b,
                ">" => a > b,
                ">=" => a >= b,
                _ => false,
            },
            _ => false,
        },
    };
    ok != flt.negate
}

fn matches_kind(f: &Format, k: Kind) -> bool {
    match k {
        Kind::Combined => f.has_video() && f.has_audio(),
        Kind::Any => true,
        Kind::VideoOnly => f.has_video() && !f.has_audio(),
        Kind::HasVideo => f.has_video(),
        Kind::AudioOnly => f.has_audio() && !f.has_video(),
        Kind::HasAudio => f.has_audio(),
    }
}

/// `formats` must be sorted worst -> best.
fn pick<'a>(formats: &'a [Format], item: &Item) -> Option<&'a Format> {
    let ok = |f: &&Format| item.filters.iter().all(|flt| check(f, flt));
    match &item.atom {
        Atom::Id(id) => formats.iter().filter(ok).find(|f| &f.format_id == id),
        // "best format of this extension served as a single file"
        Atom::Ext(ext) => {
            let audio_ext = matches!(ext.as_str(), "m4a" | "mp3" | "aac" | "ogg" | "wav");
            formats.iter().rev().filter(ok).find(|f| f.ext() == ext && f.has_audio() && (audio_ext || f.has_video()))
        }
        Atom::Best { video, worst } => {
            // yt-dlp: with "incomplete formats" (all video-only or all audio-only)
            // best/worst fall back to any format
            let incomplete = formats.iter().all(|f| !f.has_audio()) || formats.iter().all(|f| !f.has_video());
            let kind = if *video == Kind::Combined && incomplete { Kind::Any } else { *video };
            let mut it = formats.iter().filter(ok).filter(|f| matches_kind(f, kind));
            if *worst { it.next() } else { it.next_back() }
        }
    }
}

/// Select formats. Returns 1 format, or several to merge (video first).
pub fn select(formats: &[Format], spec: &str) -> Result<Vec<Format>> {
    if formats.is_empty() {
        return Err(Error::FormatNotAvailable("no formats found".into()));
    }
    for alt in parse(spec)? {
        let picked: Option<Vec<Format>> = alt.iter().map(|it| pick(formats, it).cloned()).collect();
        if let Some(p) = picked {
            return Ok(drop_extra_streams(p));
        }
    }
    Err(Error::FormatNotAvailable(spec.into()))
}

/// Like yt-dlp without `--audio-multistreams`/`--video-multistreams`: a
/// format that would add a second video or a second audio stream is dropped,
/// so `bv*+ba` on a video that already has audio yields just that video.
fn drop_extra_streams(picked: Vec<Format>) -> Vec<Format> {
    let (mut have_v, mut have_a) = (false, false);
    let mut out: Vec<Format> = Vec::with_capacity(picked.len());
    for f in picked {
        if (!f.has_video() && !f.has_audio()) || out.iter().any(|o| o.format_id == f.format_id) {
            continue;
        }
        if (f.has_video() && have_v) || (f.has_audio() && have_a) {
            continue;
        }
        have_v |= f.has_video();
        have_a |= f.has_audio();
        out.push(f);
    }
    out
}

/// Container for merging the selected formats (mp4 when compatible).
pub fn merge_ext(selected: &[Format]) -> &'static str {
    let exts: Vec<&str> = selected.iter().map(Format::ext).collect();
    if exts.iter().all(|e| matches!(*e, "mp4" | "m4a" | "mov")) {
        "mp4"
    } else if exts.iter().all(|e| *e == "webm") {
        "webm"
    } else {
        "mkv"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(id: &str, h: Option<u32>, v: &str, a: &str, ext: &str) -> Format {
        Format {
            format_id: id.into(),
            height: h,
            vcodec: Some(v.into()),
            acodec: Some(a.into()),
            ext: Some(ext.into()),
            url: "https://x".into(),
            ..Default::default()
        }
    }

    fn sample() -> Vec<Format> {
        let mut v = vec![
            fmt("18", Some(360), "avc1", "mp4a", "mp4"),
            fmt("137", Some(1080), "avc1", "none", "mp4"),
            fmt("248", Some(1080), "vp9", "none", "webm"),
            fmt("136", Some(720), "avc1", "none", "mp4"),
            fmt("140", None, "none", "mp4a", "m4a"),
            fmt("251", None, "none", "opus", "webm"),
        ];
        sort_formats(&mut v);
        v
    }

    fn ids(v: Vec<Format>) -> Vec<String> {
        v.into_iter().map(|f| f.format_id).collect()
    }

    #[test]
    fn selection() {
        let f = sample();
        assert_eq!(ids(select(&f, "bv*+ba/b").unwrap()), ["248", "251"]);
        assert_eq!(ids(select(&f, "bv[ext=mp4]+ba[ext=m4a]/b").unwrap()), ["137", "140"]);
        assert_eq!(ids(select(&f, "bv[height<=720]+ba").unwrap()), ["136", "251"]);
        assert_eq!(ids(select(&f, "b").unwrap()), ["18"]);
        assert_eq!(ids(select(&f, "bv[vcodec^=avc]").unwrap()), ["137"]);
        assert_eq!(ids(select(&f, "999/140").unwrap()), ["140"]);
        assert_eq!(ids(select(&f, "bv[height>2000]/w").unwrap()), ["18"]);
        assert_eq!(ids(select(&f, "mp4").unwrap()), ["18"]);
        assert!(select(&f, "bv[height>2000]").is_err());
        // video that already has audio is not merged with another audio
        assert_eq!(ids(select(&f, "18+ba").unwrap()), ["18"]);
        // silent video: every format is video-only, "b" still picks one
        let silent: Vec<Format> = f.iter().filter(|x| x.has_video() && !x.has_audio()).cloned().collect();
        assert_eq!(ids(select(&silent, "bv*+ba/b").unwrap()), ["248"]);
    }
}
