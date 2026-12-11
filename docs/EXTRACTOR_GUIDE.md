# Writing an extractor

An extractor turns a page URL into an `Extracted` value: one `Info` (a video)
or a `Playlist` of `Info`s (carousel posts, threads with several videos).
Everything is a port of the matching yt-dlp extractor; field names follow
yt-dlp's JSON so `rdlp -J URL` and `yt-dlp -J URL` can be compared directly.

## Skeleton

```rust
use crate::client::Client;
use crate::error::{Error, OrExtract, Result};
use crate::info::{Extracted, Format, Info};
use crate::utils::Pick; // .str_at("/a/b"), .u64_at, .f64_at, .u32_at, .arr_at

const KEY: &str = "Site";

crate::extractor!(IE, "Site", r"^https?://(?:www\.)?site\.com/v/(?P<id>\d+)", extract);

async fn extract(c: &Client, url: &str) -> Result<Extracted> {
    let id = crate::extractor::match_url(&IE, url)
        .and_then(|m| m.name("id").map(|x| x.as_str().to_string()))
        .or_extract(KEY, "video id")?;
    let html = c.get_text(url).await?;
    let data = crate::utils::search_json(&html, r"window\.__DATA__\s*=").or_extract(KEY, "page data")?;
    let mut info = Info { id, title: data.str_at("/title").unwrap_or_default(), ..Default::default() };
    info.formats.push(Format { format_id: "mp4".into(), url: data.str_at("/video/url").or_extract(KEY, "video url")?, ..Default::default() });
    Ok(Extracted::Video(info))
}
```

`Client::extract` calls `finalize()` afterwards, which fills `extractor`,
`extractor_key`, `webpage_url`, `upload_date` (from `timestamp`), `thumbnail`,
format `ext`/`protocol`, copies `Info.http_headers` into every format and sorts
formats worst to best. Do not sort yourself.

## Rules

- **Performance first.** Fewest HTTP requests possible. Prefer a JSON API over
  scraping when both exist. Run independent requests concurrently
  (`tokio::join!` / `futures_util::future::join_all`). Compile regexes once
  (`static RE: LazyLock<Regex>`). No new crates unless unavoidable.
- **Formats.** Set `vcodec`/`acodec` to `"none"` for video-only / audio-only
  streams; leave them `None` only when unknown. Fill `width`, `height`, `fps`,
  `tbr`, `filesize` when the site gives them. HLS: use
  `crate::hls::extract_formats(c, url, "hls", &headers)` (or
  `formats_from_master` when you already have the text). Format ids should
  match yt-dlp's where practical.
- **Headers/cookies.** Per-format headers go in `Format.http_headers`; headers
  for every format in `Info.http_headers` (e.g. `Referer`). Cookies set by the
  site are kept in the client jar and sent automatically, including by the
  downloader. `c.cookie(url, name)` reads one; `c.set_cookie(url, "a=b; Domain=.x.com; Path=/")` sets one.
- **Errors.** `Error::extract(KEY, "...")` when parsing fails (the client then
  falls back to yt-dlp if installed). `Error::login(KEY, "...")` when content
  needs a logged-in session; that does not fall back.
- **Multiple videos** in one post: return `Extracted::Playlist(Playlist { id, title, entries, .. })`
  with ids like yt-dlp's.
- **Tests.** Unit tests for pure parsing (`#[cfg(test)]`). Live checks are
  manual: `cargo run -- --no-fallback -J URL` vs `yt-dlp -J URL`.

## Helpers (`crate::utils`)

`search_json`, `parse_json_prefix`, `search`, `capture`, `og_search`,
`html_title`, `html_unescape`, `js_unescape`, `num`, `parse_duration`,
`determine_ext`, `mimetype_to_ext`, `parse_codecs`, `urljoin`, `query_param`,
`parse_iso8601`, `unified_timestamp`, `title_from_text`. JavaScript:
`crate::js::run(c, code)` runs code with deno/node/bun and returns stdout.
