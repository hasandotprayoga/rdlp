//! Small helpers shared by extractors (ports of yt-dlp's `utils`).

use regex_lite::Regex;
use serde_json::Value;

/// Find `start_pattern` (a regex) in `text`, then parse the JSON object/array
/// that begins right after it. Like yt-dlp's `_search_json`.
pub fn search_json(text: &str, start_pattern: &str) -> Option<Value> {
    let re = Regex::new(start_pattern).ok()?;
    for m in re.find_iter(text) {
        let rest = text[m.end()..].trim_start();
        if let Some(v) = parse_json_prefix(rest) {
            return Some(v);
        }
    }
    None
}

/// Parse the first balanced JSON object/array at the start of `s`.
pub fn parse_json_prefix(s: &str) -> Option<Value> {
    let end = json_prefix_end(s)?;
    serde_json::from_str(&s[..end]).ok()
}

/// Byte length of the balanced `{...}` / `[...]` at the start of `s`.
pub fn json_prefix_end(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let (open, close) = match bytes.first()? {
        b'{' => (b'{', b'}'),
        b'[' => (b'[', b']'),
        _ => return None,
    };
    let (mut depth, mut in_str, mut esc) = (0usize, false, false);
    for (i, &b) in bytes.iter().enumerate() {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            _ if b == open => depth += 1,
            _ if b == close => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// First capture group (or whole match) of `pattern` in `text`.
pub fn search(pattern: &str, text: &str) -> Option<String> {
    let re = Regex::new(pattern).ok()?;
    let c = re.captures(text)?;
    c.get(1).or_else(|| c.get(0)).map(|m| m.as_str().to_string())
}

/// Named capture `name` of `re` in `text`.
pub fn capture(re: &Regex, text: &str, name: &str) -> Option<String> {
    re.captures(text)?.name(name).map(|m| m.as_str().to_string())
}

/// Content of `<meta property|name="name" content="...">`.
pub fn og_search(html: &str, name: &str) -> Option<String> {
    let n = regex_lite::escape(name);
    let pats = [
        format!(r#"<meta[^>]+(?:property|name)=["'](?:og:)?{n}["'][^>]*content=["']([^"']*)["']"#),
        format!(r#"<meta[^>]+content=["']([^"']*)["'][^>]*(?:property|name)=["'](?:og:)?{n}["']"#),
    ];
    pats.iter().find_map(|p| search(p, html)).map(|s| html_unescape(&s))
}

pub fn html_title(html: &str) -> Option<String> {
    search(r"(?s)<title[^>]*>(.*?)</title>", html).map(|s| html_unescape(s.trim()))
}

/// Decode HTML entities (named subset + numeric).
pub fn html_unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let end = rest[1..].find(';').map(|e| e + 1).filter(|&e| e <= 10);
        let Some(end) = end else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let ent = &rest[1..end];
        let ch = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{a0}'),
            _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32)
            }
            _ if ent.starts_with('#') => ent[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Decode `\uXXXX`, `\/`, `\"` escapes found in JS string literals.
pub fn js_unescape(s: &str) -> String {
    serde_json::from_str::<String>(&format!("\"{s}\"")).unwrap_or_else(|_| s.replace("\\/", "/"))
}

/// Lenient number from JSON number or numeric string.
pub fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().replace(',', "").parse().ok(),
        _ => None,
    }
}

/// JSON-pointer helpers: `v.pointer("/a/0/b")` with lenient typing.
pub trait Pick {
    fn str_at(&self, ptr: &str) -> Option<String>;
    fn f64_at(&self, ptr: &str) -> Option<f64>;
    fn u64_at(&self, ptr: &str) -> Option<u64>;
    fn u32_at(&self, ptr: &str) -> Option<u32>;
    fn arr_at(&self, ptr: &str) -> &[Value];
}

impl Pick for Value {
    fn str_at(&self, ptr: &str) -> Option<String> {
        match self.pointer(ptr)? {
            Value::String(s) if !s.is_empty() => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        }
    }
    fn f64_at(&self, ptr: &str) -> Option<f64> {
        self.pointer(ptr).and_then(num)
    }
    fn u64_at(&self, ptr: &str) -> Option<u64> {
        self.f64_at(ptr).filter(|n| *n >= 0.0).map(|n| n as u64)
    }
    fn u32_at(&self, ptr: &str) -> Option<u32> {
        self.u64_at(ptr).and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0)
    }
    fn arr_at(&self, ptr: &str) -> &[Value] {
        self.pointer(ptr).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
    }
}

/// `1:02:03` / `02:03` / `123` / `PT1H2M3S` -> seconds.
pub fn parse_duration(s: &str) -> Option<f64> {
    let s = s.trim();
    if let Some(iso) = s.strip_prefix("PT").or_else(|| s.strip_prefix("pt")) {
        let mut total = 0.0;
        let mut cur = String::new();
        for c in iso.chars() {
            match c.to_ascii_uppercase() {
                'H' => total += cur.parse::<f64>().ok()? * 3600.0,
                'M' => total += cur.parse::<f64>().ok()? * 60.0,
                'S' => total += cur.parse::<f64>().ok()?,
                _ => {
                    cur.push(c);
                    continue;
                }
            }
            cur.clear();
        }
        return Some(total);
    }
    let mut total = 0.0;
    for part in s.split(':') {
        total = total * 60.0 + part.trim().parse::<f64>().ok()?;
    }
    Some(total)
}

/// Extension from a URL path (`.../video.mp4?x=1` -> `mp4`).
pub fn determine_ext(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next()?;
    let last = path.rsplit('/').next()?;
    let (_, ext) = last.rsplit_once('.')?;
    let ext = ext.to_ascii_lowercase();
    (1..=5).contains(&ext.len()).then_some(ext).filter(|e| e.chars().all(|c| c.is_ascii_alphanumeric()))
}

pub fn mimetype_to_ext(mime: &str) -> Option<&'static str> {
    let m = mime.split(';').next()?.trim().to_ascii_lowercase();
    Some(match m.as_str() {
        "video/mp4" => "mp4",
        "audio/mp4" => "m4a",
        "video/webm" => "webm",
        "audio/webm" => "webm",
        "audio/mpeg" => "mp3",
        "application/x-mpegurl" | "application/vnd.apple.mpegurl" => "m3u8",
        "application/dash+xml" => "mpd",
        "video/mp2t" => "ts",
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        _ => return None,
    })
}

/// Split an RFC 6381 codecs string into (vcodec, acodec).
pub fn parse_codecs(codecs: &str) -> (Option<String>, Option<String>) {
    let (mut v, mut a) = (None, None);
    for c in codecs.split(',').map(str::trim).filter(|c| !c.is_empty()) {
        let base = c.split('.').next().unwrap_or(c).to_ascii_lowercase();
        let is_video = matches!(
            base.as_str(),
            "avc1" | "avc2" | "avc3" | "avc4" | "vp9" | "vp8" | "vp09" | "hev1" | "hvc1" | "h264" | "h265" | "av01" | "dvh1" | "dvhe"
        );
        let is_audio = matches!(base.as_str(), "mp4a" | "opus" | "vorbis" | "mp3" | "aac" | "ac-3" | "ec-3" | "flac" | "alac");
        if is_video && v.is_none() {
            v = Some(c.to_string());
        } else if is_audio && a.is_none() {
            a = Some(c.to_string());
        }
    }
    (v, a)
}

/// Resolve `rel` against `base`.
pub fn urljoin(base: &str, rel: &str) -> String {
    if rel.starts_with("http://") || rel.starts_with("https://") {
        return rel.to_string();
    }
    url::Url::parse(base).and_then(|b| b.join(rel)).map(|u| u.to_string()).unwrap_or_else(|_| rel.to_string())
}

/// Value of query parameter `name` in `url`.
pub fn query_param(u: &str, name: &str) -> Option<String> {
    url::Url::parse(u).ok()?.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned())
}

/// Unix timestamp -> `YYYYMMDD` (UTC).
pub fn ymd_from_timestamp(ts: i64) -> String {
    let days = ts.div_euclid(86_400);
    // Howard Hinnant's civil_from_days
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}{m:02}{d:02}")
}

/// `YYYY-MM-DDTHH:MM:SS[.fff][Z|+hh:mm]` -> unix timestamp.
pub fn parse_iso8601(s: &str) -> Option<f64> {
    let re = Regex::new(r"^(\d{4})-(\d{2})-(\d{2})[T ](\d{2}):(\d{2}):(\d{2})(\.\d+)?(Z|[+-]\d{2}:?\d{2})?").ok()?;
    let c = re.captures(s.trim())?;
    let g = |i: usize| c.get(i).map(|m| m.as_str().parse::<i64>().unwrap_or(0)).unwrap_or(0);
    let (y, mo, d) = (g(1), g(2), g(3));
    let (yy, mm) = if mo <= 2 { (y - 1, mo + 9) } else { (y, mo - 3) };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * mm + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let mut ts = days * 86_400 + g(4) * 3600 + g(5) * 60 + g(6);
    if let Some(tz) = c.get(8).map(|m| m.as_str()).filter(|t| *t != "Z") {
        let sign = if tz.starts_with('-') { -1 } else { 1 };
        let digits: String = tz[1..].chars().filter(char::is_ascii_digit).collect();
        let h: i64 = digits.get(..2)?.parse().ok()?;
        let m: i64 = digits.get(2..4)?.parse().ok()?;
        ts -= sign * (h * 3600 + m * 60);
    }
    Some(ts as f64)
}

/// Parse common date formats into a unix timestamp: ISO 8601 and
/// RFC 2822 (`Thu, 25 Jun 2020 08:27:02 +0000`).
pub fn unified_timestamp(s: &str) -> Option<f64> {
    if let Some(t) = parse_iso8601(s) {
        return Some(t);
    }
    let re = Regex::new(r"(\d{1,2})\s+([A-Za-z]{3})[a-z]*\s+(\d{4})\s+(\d{2}):(\d{2})(?::(\d{2}))?\s*(GMT|UTC|Z|[+-]\d{4})?").ok()?;
    let c = re.captures(s)?;
    let months = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    let mon = months.iter().position(|m| c[2].eq_ignore_ascii_case(m))? + 1;
    let tz = match c.get(7).map(|m| m.as_str()) {
        Some(t) if t.starts_with('+') || t.starts_with('-') => format!("{}:{}", &t[..3], &t[3..]),
        _ => "Z".into(),
    };
    let iso = format!(
        "{}-{:02}-{:02}T{}:{}:{}{}",
        &c[3],
        mon,
        c[1].parse::<u32>().ok()?,
        &c[4],
        &c[5],
        c.get(6).map_or("00", |m| m.as_str()),
        tz
    );
    parse_iso8601(&iso)
}

/// Make a string safe to use as a file name.
pub fn sanitize_filename(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => out.push(match c {
                '/' | '\\' => '⧸',
                ':' => '：',
                '?' => '？',
                '"' => '＂',
                '*' => '＊',
                '<' => '＜',
                '>' => '＞',
                _ => '｜',
            }),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    let out = out.trim().trim_start_matches('.').to_string();
    if out.is_empty() { "_".into() } else { out }
}

/// Truncate to at most `max` bytes on a char boundary.
pub fn truncate_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Build a title from free text (first line, trimmed to ~ 100 chars).
pub fn title_from_text(text: &str, fallback: &str) -> String {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    if line.is_empty() {
        return fallback.to_string();
    }
    let t: String = line.chars().take(100).collect();
    if t.len() < line.len() { format!("{t}…") } else { t }
}

/// Human-readable byte count.
pub fn format_bytes(n: f64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n;
    let mut i = 0;
    while v >= 1024.0 && i < units.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    format!("{v:.2} {}", units[i])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_prefix() {
        let s = r#"{"a":"}{\"","b":[1,{"c":2}]};var x"#;
        assert_eq!(parse_json_prefix(s).unwrap()["b"][1]["c"], 2);
        assert_eq!(search_json(r#"window.__DATA__ = {"x":1};"#, r"__DATA__\s*=").unwrap()["x"], 1);
    }

    #[test]
    fn dates() {
        assert_eq!(ymd_from_timestamp(1_700_000_000), "20231114");
        assert_eq!(parse_iso8601("2023-11-14T22:13:20Z"), Some(1_700_000_000.0));
        assert_eq!(parse_iso8601("2023-11-15T05:13:20+07:00"), Some(1_700_000_000.0));
        assert_eq!(unified_timestamp("Thu, 25 Jun 2020 08:27:02 +0000"), Some(1_593_073_622.0));
    }

    #[test]
    fn misc() {
        assert_eq!(parse_duration("1:02:03"), Some(3723.0));
        assert_eq!(parse_duration("PT1M5S"), Some(65.0));
        assert_eq!(html_unescape("a &amp; b &#39;c&#x27; &bogus"), "a & b 'c' &bogus");
        assert_eq!(determine_ext("https://x/y/z.MP4?a=b"), Some("mp4".into()));
        assert_eq!(sanitize_filename("a/b: c?"), "a⧸b： c？");
    }
}
