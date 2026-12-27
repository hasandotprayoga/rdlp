//! The entry point of the library: an HTTP client with cookies plus options.

use crate::error::{Error, Result};
use crate::info::{Extracted, Info};
use reqwest::cookie::{CookieStore, Jar};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{RequestBuilder, Response};
use serde::de::DeserializeOwned;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Once};
use std::time::Duration;

/// Default desktop browser User-Agent.
pub const CHROME_UA: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36";

#[derive(Debug, Clone)]
pub struct Options {
    pub user_agent: String,
    /// Netscape `cookies.txt` file.
    pub cookies_file: Option<PathBuf>,
    /// `http://`, `https://` or `socks5://` proxy.
    pub proxy: Option<String>,
    pub verbose: bool,
    pub quiet: bool,
    /// Parallel connections per file (HTTP ranges / HLS segments); the
    /// starting count when `max_concurrency` is larger.
    pub concurrency: usize,
    /// Upper limit for automatic connection scaling of HTTP downloads.
    /// Connections are added while they make the download faster.
    /// Equal to `concurrency` = fixed count.
    pub max_concurrency: usize,
    /// Bytes per HTTP range request.
    pub chunk_size: u64,
    pub retries: u32,
    /// Stop after this many items of a profile listing (`None` = all).
    pub playlist_end: Option<usize>,
    pub timeout: Duration,
    /// Use the `yt-dlp` executable for URLs no native extractor handles.
    pub ytdlp_fallback: bool,
    pub ytdlp_path: Option<PathBuf>,
    pub ffmpeg_path: Option<PathBuf>,
    /// deno / node / bun, for YouTube JS challenges.
    pub js_runtime: Option<PathBuf>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            user_agent: CHROME_UA.into(),
            cookies_file: None,
            proxy: None,
            verbose: false,
            quiet: false,
            concurrency: 8,
            max_concurrency: 16,
            chunk_size: 10 * 1024 * 1024,
            retries: 5,
            playlist_end: None,
            timeout: Duration::from_secs(30),
            ytdlp_fallback: true,
            ytdlp_path: None,
            ffmpeg_path: None,
            js_runtime: None,
        }
    }
}

/// Cheap to clone (shares the connection pool and cookie jar).
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    jar: Arc<Jar>,
    opts: Arc<Options>,
}

fn install_crypto() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

impl Client {
    pub fn new(opts: Options) -> Result<Self> {
        install_crypto();
        let jar = Arc::new(Jar::default());
        if let Some(path) = &opts.cookies_file {
            load_cookie_file(&jar, path)?;
        }
        let mut b = reqwest::Client::builder()
            .user_agent(opts.user_agent.clone())
            .cookie_provider(jar.clone())
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(opts.timeout)
            .pool_max_idle_per_host(opts.concurrency.max(opts.max_concurrency).max(4))
            .tcp_nodelay(true)
            .default_headers({
                let mut h = HeaderMap::new();
                h.insert("accept-language", HeaderValue::from_static("en-US,en;q=0.9"));
                h
            });
        if let Some(p) = &opts.proxy {
            b = b.proxy(reqwest::Proxy::all(proxy_url(p))?);
        }
        Ok(Self { http: b.build()?, jar, opts: Arc::new(opts) })
    }

    pub fn options(&self) -> &Options {
        &self.opts
    }

    /// The underlying reqwest client.
    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    pub fn get(&self, url: &str) -> RequestBuilder {
        self.http.get(url)
    }

    pub fn post(&self, url: &str) -> RequestBuilder {
        self.http.post(url)
    }

    /// Send and fail on non-2xx status.
    pub async fn send(&self, req: RequestBuilder) -> Result<Response> {
        let resp = req.send().await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(Error::Status { status: status.as_u16(), url: resp.url().to_string() });
        }
        Ok(resp)
    }

    pub async fn text(&self, req: RequestBuilder) -> Result<String> {
        Ok(self.send(req).await?.text().await?)
    }

    pub async fn json<T: DeserializeOwned>(&self, req: RequestBuilder) -> Result<T> {
        let bytes = self.send(req).await?.bytes().await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// GET a page as text.
    pub async fn get_text(&self, url: &str) -> Result<String> {
        self.debug(&format!("GET {url}"));
        self.text(self.get(url)).await
    }

    /// Cookie `name` that would be sent to `url`.
    pub fn cookie(&self, url: &str, name: &str) -> Option<String> {
        let u = url::Url::parse(url).ok()?;
        let header = self.jar.cookies(&u)?;
        header.to_str().ok()?.split("; ").find_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            (k == name).then(|| v.to_string())
        })
    }

    /// `Cookie:` header value for `url`.
    pub fn cookie_header(&self, url: &str) -> Option<String> {
        let u = url::Url::parse(url).ok()?;
        self.jar.cookies(&u)?.to_str().ok().map(str::to_string)
    }

    /// Add a cookie, e.g. `set_cookie("https://x.com", "a=b; Domain=.x.com; Path=/")`.
    pub fn set_cookie(&self, url: &str, cookie: &str) {
        if let Ok(u) = url::Url::parse(url) {
            self.jar.add_cookie_str(cookie, &u);
        }
    }

    pub fn debug(&self, msg: &str) {
        if self.opts.verbose {
            eprintln!("[debug] {msg}");
        }
    }

    pub fn warn(&self, msg: &str) {
        if !self.opts.quiet {
            use std::io::IsTerminal;
            // start on a clean line when a progress/spinner line is showing
            let clear = if std::io::stderr().is_terminal() { "\r\x1b[K" } else { "" };
            eprintln!("{clear}WARNING: {msg}");
        }
    }

    /// Extract media info from `url`.
    pub async fn extract(&self, url: &str) -> Result<Extracted> {
        let url = clean_url(url);
        let url = url.as_str();
        match crate::extractor::find(url) {
            Some(ie) => {
                self.debug(&format!("[{}] extracting {url}", ie.key));
                match (ie.run)(self, url).await {
                    Ok(mut r) => {
                        r.finalize(ie.key, url);
                        Ok(r)
                    }
                    // a network problem (blocked site, no connection) or rate limit would fail in yt-dlp too
                    Err(e) if self.opts.ytdlp_fallback && self.ytdlp().is_some() && !matches!(e, Error::LoginRequired { .. } | Error::RateLimited { .. }) && !e.is_network() => {
                        self.warn(&format!("{e}; falling back to yt-dlp"));
                        crate::ytdlp::extract(self, url).await
                    }
                    Err(e) => Err(e),
                }
            }
            None if self.opts.ytdlp_fallback && self.ytdlp().is_some() => {
                self.debug("no native extractor; using yt-dlp");
                crate::ytdlp::extract(self, url).await
            }
            None => Err(Error::Unsupported(url.into())),
        }
    }

    /// Profile listings only carry links ([`Info::link`]), because media
    /// URLs expire. This fetches the real item(s) behind such an entry;
    /// anything else is returned as is.
    pub async fn resolve(&self, info: Info) -> Result<Vec<Info>> {
        match &info.webpage_url {
            Some(url) if info.link => Ok(self.extract(url).await?.into_entries()),
            _ => Ok(vec![info]),
        }
    }

    pub fn ffmpeg(&self) -> Option<PathBuf> {
        self.opts.ffmpeg_path.clone().or_else(|| which("ffmpeg"))
    }

    pub fn ytdlp(&self) -> Option<PathBuf> {
        self.opts.ytdlp_path.clone().or_else(|| which("yt-dlp"))
    }

    pub fn js_runtime(&self) -> Option<PathBuf> {
        self.opts.js_runtime.clone().or_else(|| ["deno", "node", "bun"].into_iter().find_map(which))
    }
}

/// Undo shell escaping that ends up inside quoted URLs (zsh `url-quote-magic`
/// turns `?v=` into `\?v\=`), and trim whitespace / surrounding quotes.
pub fn clean_url(url: &str) -> String {
    let url = url.trim().trim_matches(|c| c == '"' || c == '\'' || c == '<' || c == '>');
    let mut out = String::with_capacity(url.len());
    let mut chars = url.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek().is_some_and(|n| "?=&#!*()[]{}~;$|'\"<> ".contains(*n)) {
            continue;
        }
        out.push(c);
    }
    out
}

/// `socks5://` resolves host names locally, so a DNS-level block on the local
/// network still applies through the proxy. Use remote resolution
/// (`socks5h://`) instead, which is what people expect from a SOCKS proxy.
/// Write `socks5l://` to force local resolution.
pub fn proxy_url(p: &str) -> String {
    let p = p.trim();
    if let Some(rest) = p.strip_prefix("socks5://") {
        format!("socks5h://{rest}")
    } else if let Some(rest) = p.strip_prefix("socks5l://") {
        format!("socks5://{rest}")
    } else if !p.contains("://") {
        format!("http://{p}")
    } else {
        p.to_string()
    }
}

/// Find an executable on `PATH`.
pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let exts: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ""] } else { &[""] };
    std::env::split_paths(&path).find_map(|dir| {
        exts.iter().map(|e| dir.join(format!("{name}{e}"))).find(|p| p.is_file())
    })
}

/// Load a Netscape-format cookies.txt file into the jar.
fn load_cookie_file(jar: &Jar, path: &Path) -> Result<()> {
    let text = std::fs::read_to_string(path)?;
    for line in text.lines() {
        let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 7 {
            continue;
        }
        let (domain, path, secure, name, value) = (parts[0], parts[2], parts[3], parts[5], parts[6]);
        let host = domain.trim_start_matches('.');
        let Ok(u) = url::Url::parse(&format!("https://{host}{path}")) else { continue };
        let mut c = format!("{name}={value}; Path={path}");
        if domain.starts_with('.') {
            c.push_str(&format!("; Domain={domain}"));
        }
        if secure.eq_ignore_ascii_case("TRUE") {
            c.push_str("; Secure");
        }
        jar.add_cookie_str(&c, &u);
    }
    Ok(())
}

/// Build a header map from pairs (skips invalid entries).
pub fn headers<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (k, v) in pairs {
        if let (Ok(k), Ok(v)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
            h.insert(k, v);
        }
    }
    h
}

#[cfg(test)]
mod tests {
    #[test]
    fn clean_url() {
        assert_eq!(super::clean_url(r"https://www.youtube.com/watch\?v\=m3WKUmcxSrE"), "https://www.youtube.com/watch?v=m3WKUmcxSrE");
        assert_eq!(super::clean_url(" 'https://x.com/a?b=1&c=2' "), "https://x.com/a?b=1&c=2");
        assert_eq!(super::proxy_url("socks5://127.0.0.1:1080"), "socks5h://127.0.0.1:1080");
        assert_eq!(super::proxy_url("socks5h://127.0.0.1:1080"), "socks5h://127.0.0.1:1080");
        assert_eq!(super::proxy_url("1.2.3.4:3128"), "http://1.2.3.4:3128");
    }
}
