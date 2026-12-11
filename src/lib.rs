//! # rdlp
//!
//! Fast, lightweight video downloader. A Rust port of the yt-dlp extractors
//! for YouTube, TikTok, Douyin, Instagram, Facebook, X, Threads, Pinterest,
//! XiaoHongShu and Vidio, with a parallel downloader. Other sites
//! fall back to the `yt-dlp` executable when it is installed.
//!
//! ```no_run
//! # async fn demo() -> rdlp::Result<()> {
//! let client = rdlp::Client::new(rdlp::Options::default())?;
//! let media = client.extract("https://youtu.be/dQw4w9WgXcQ").await?;
//! for info in media.into_entries() {
//!     println!("{} ({} formats)", info.title, info.formats.len());
//!     let done = rdlp::download(&client, &info, &rdlp::DownloadOptions::default()).await?;
//!     println!("saved {} ({} bytes in {:?})", done.path.display(), done.file_size, done.download_time);
//! }
//! # Ok(()) }
//! ```

pub mod client;
pub mod download;
pub mod error;
pub mod extractor;
pub mod format;
pub mod hls;
pub mod info;
pub mod js;
pub mod template;
pub mod utils;
mod ytdlp;

pub use client::{Client, Options};
pub use download::{DownloadOptions, Downloaded, Event, Progress, download};
pub use error::{Error, Result};
pub use info::{Extracted, Format, Info, Playlist};
