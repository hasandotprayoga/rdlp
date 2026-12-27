use thiserror::Error;

/// Every error the library can return.
#[derive(Debug, Error)]
pub enum Error {
    #[error("unsupported URL: {0}")]
    Unsupported(String),
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("HTTP {status} for {url}")]
    Status { status: u16, url: String },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    /// Extractor could not find what it needed in the site response.
    #[error("[{extractor}] {message}")]
    Extract { extractor: &'static str, message: String },
    /// The content needs a logged-in session (pass cookies).
    #[error("[{extractor}] login or cookies required: {message}")]
    LoginRequired { extractor: &'static str, message: String },
    /// The site refuses more requests from this connection for a while.
    #[error("[{extractor}] rate limit exceeded: the site is refusing more requests from this connection for now")]
    RateLimited { extractor: &'static str },
    #[error("requested format not available: {0}")]
    FormatNotAvailable(String),
    #[error("ffmpeg: {0}")]
    Ffmpeg(String),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// Could not reach the site at all (DNS, TLS, refused, timeout).
    pub fn is_network(&self) -> bool {
        matches!(self, Error::Http(e) if e.is_connect() || e.is_timeout())
    }

    /// Full message including the underlying causes (TLS details etc.).
    pub fn detail(&self) -> String {
        let mut s = self.to_string();
        let mut src = std::error::Error::source(self);
        while let Some(e) = src {
            let m = e.to_string();
            if !s.contains(&m) {
                s.push_str(": ");
                s.push_str(&m);
            }
            src = e.source();
        }
        s
    }

    /// A plain-language hint for common failures, if any.
    pub fn hint(&self) -> Option<&'static str> {
        let d = self.detail().to_lowercase();
        if d.contains("socks proxy") || d.contains("proxy connect") || (d.contains("proxy") && d.contains("connection refused")) {
            Some("The proxy is not reachable. Make sure it is running (for an SSH tunnel: keep `ssh -N -D 1080 user@server` open in another terminal, or start it with `ssh -f -N -D 1080 user@server`).")
        } else if d.contains("certificate") || d.contains("notvalidforname") || d.contains("unknownissuer") {
            Some("The server that answered is not the real site (its certificate does not match). This usually means the site is blocked by your internet provider or network. Try another network, a VPN, or --proxy.")
        } else if d.contains("dns") || d.contains("failed to lookup") || d.contains("nodename nor servname") {
            Some("The site's address could not be found. Check your internet connection, or the site may be blocked on this network.")
        } else if self.is_network() {
            Some("Could not connect to the site. Check your internet connection, or the site may be blocked on this network.")
        } else if matches!(self, Error::RateLimited { .. }) {
            Some("Wait a while before trying again. For profiles, --playlist-end N needs fewer requests.")
        } else if matches!(self, Error::LoginRequired { .. }) {
            Some("Export your browser cookies to a cookies.txt file and pass it with --cookies cookies.txt.")
        } else {
            None
        }
    }
    pub fn extract(extractor: &'static str, message: impl Into<String>) -> Self {
        Error::Extract { extractor, message: message.into() }
    }
    pub fn login(extractor: &'static str, message: impl Into<String>) -> Self {
        Error::LoginRequired { extractor, message: message.into() }
    }
}

/// `opt.ok_or_else(|| Error::extract(..))` shorthand.
pub trait OrExtract<T> {
    fn or_extract(self, extractor: &'static str, what: &str) -> Result<T>;
}

impl<T> OrExtract<T> for Option<T> {
    fn or_extract(self, extractor: &'static str, what: &str) -> Result<T> {
        self.ok_or_else(|| Error::extract(extractor, format!("unable to extract {what}")))
    }
}
