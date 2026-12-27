//! Site extractors and URL dispatch.
//!
//! Each extractor is a `pub const` [`ExtractorInfo`] declared with the
//! [`extractor!`](crate::extractor) macro and listed in [`ALL`].

use crate::client::Client;
use crate::error::Result;
use crate::info::Extracted;
use regex_lite::Regex;
use std::future::Future;
use std::pin::Pin;
use std::sync::LazyLock;

pub mod facebook;
pub mod instagram;
pub mod pinterest;
pub mod threads;
pub mod tiktok;
pub mod twitter;
pub mod vidio;
pub mod xiaohongshu;
pub mod youtube;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type RunFn = for<'a> fn(&'a Client, &'a str) -> BoxFut<'a, Result<Extracted>>;

pub struct ExtractorInfo {
    /// Same key as the yt-dlp extractor (`Youtube`, `TikTok`, ...).
    pub key: &'static str,
    /// Regex matched against the URL.
    pub pattern: &'static str,
    pub run: RunFn,
}

/// Declare an extractor: `extractor!(IE, "Key", r"pattern", async_fn);`
/// where `async fn async_fn(c: &Client, url: &str) -> Result<Extracted>`.
#[macro_export]
macro_rules! extractor {
    ($name:ident, $key:literal, $pattern:expr, $func:path) => {
        pub const $name: $crate::extractor::ExtractorInfo = $crate::extractor::ExtractorInfo {
            key: $key,
            pattern: $pattern,
            run: {
                fn run<'a>(
                    c: &'a $crate::Client,
                    u: &'a str,
                ) -> $crate::extractor::BoxFut<'a, $crate::Result<$crate::Extracted>> {
                    Box::pin($func(c, u))
                }
                run
            },
        };
    };
}

/// Every native extractor, in matching order.
pub static ALL: &[ExtractorInfo] = &[
    youtube::IE,
    tiktok::DOUYIN,
    tiktok::IE,
    instagram::IE,
    instagram::USER,
    facebook::IE,
    twitter::IE,
    threads::IE,
    pinterest::IE,
    xiaohongshu::IE,
    vidio::IE,
];

static COMPILED: LazyLock<Vec<Regex>> =
    LazyLock::new(|| ALL.iter().map(|ie| Regex::new(ie.pattern).expect(ie.key)).collect());

/// The extractor that handles `url`, if any.
pub fn find(url: &str) -> Option<&'static ExtractorInfo> {
    COMPILED.iter().position(|re| re.is_match(url)).map(|i| &ALL[i])
}

/// Does `url` list many posts (a profile) rather than a single one?
pub fn is_listing(url: &str) -> bool {
    find(url).is_some_and(|ie| ie.key == instagram::USER.key)
}

/// Captures of an extractor's own pattern against `url`.
pub fn match_url<'u>(ie: &ExtractorInfo, url: &'u str) -> Option<regex_lite::Captures<'u>> {
    let i = ALL.iter().position(|x| std::ptr::eq(x, ie) || x.key == ie.key)?;
    COMPILED[i].captures(url)
}

#[cfg(test)]
mod tests {
    use super::find;

    #[test]
    fn dispatch() {
        let cases = [
            ("https://www.youtube.com/watch?v=dQw4w9WgXcQ", "Youtube"),
            ("https://youtube.com/shorts/abcdefghijk", "Youtube"),
            ("https://youtu.be/dQw4w9WgXcQ", "Youtube"),
            ("https://www.tiktok.com/@user/video/7300000000000000000", "TikTok"),
            ("https://vt.tiktok.com/ZSabc/", "TikTok"),
            ("https://www.douyin.com/video/7300000000000000000", "Douyin"),
            ("https://www.instagram.com/reel/Cxyz123/", "Instagram"),
            ("https://www.instagram.com/some.user/reel/Cxyz123/", "Instagram"),
            ("https://www.instagram.com/some.user/", "InstagramUser"),
            ("https://www.instagram.com/some.user/reels/?hl=en", "InstagramUser"),
            ("https://www.facebook.com/watch/?v=123", "Facebook"),
            ("https://x.com/user/status/1234567890", "Twitter"),
            ("https://www.threads.com/@user/post/DAbc123", "Threads"),
            ("https://www.pinterest.com/pin/123456/", "Pinterest"),
            ("https://www.xiaohongshu.com/explore/64b0e1d2000000001", "XiaoHongShu"),
            ("https://www.vidio.com/watch/1234-judul", "Vidio"),
        ];
        for (u, k) in cases {
            assert_eq!(find(u).map(|i| i.key), Some(k), "{u}");
        }
        assert!(find("https://example.com/video").is_none());
    }
}
