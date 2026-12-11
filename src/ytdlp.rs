//! Fallback: let the `yt-dlp` executable extract, then download natively.

use crate::client::Client;
use crate::error::{Error, Result};
use crate::info::Extracted;
use tokio::process::Command;

pub async fn extract(client: &Client, url: &str) -> Result<Extracted> {
    let exe = client.ytdlp().ok_or_else(|| Error::Unsupported(url.into()))?;
    let o = client.options();
    let mut cmd = Command::new(exe);
    cmd.args(["-J", "--no-warnings", "--no-progress"]);
    if let Some(c) = &o.cookies_file {
        cmd.arg("--cookies").arg(c);
    }
    if let Some(p) = &o.proxy {
        cmd.args(["--proxy", &crate::client::proxy_url(p)]);
    }
    cmd.arg("--").arg(url);
    client.debug(&format!("running {cmd:?}"));
    let out = cmd.output().await?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let line = err.lines().rev().find(|l| l.contains("ERROR")).unwrap_or(err.trim());
        return Err(Error::Other(format!("yt-dlp: {line}")));
    }
    Extracted::from_ytdlp_json(serde_json::from_slice(&out.stdout)?)
}
