# rdlp

Fast, lightweight video downloader written in Rust, usable as a **CLI** and as
a **library**. It ports the yt-dlp extractors for the sites below and adds a
parallel downloader. Options and JSON output follow yt-dlp, so it works as a
drop-in for common commands.

| Site | Status (anonymous) | `-J` time vs yt-dlp |
|---|---|---|
| YouTube (videos, Shorts, live) | works; up to 4K/HDR, no JS needed on the fast path | 0.75–1.3 s vs 1.7 s |
| TikTok | works | 0.8 s vs 1.7 s |
| Douyin | needs `--cookies` (same as yt-dlp) | – |
| Instagram (posts, reels, carousels) | works for public posts | 0.75 s vs 2.1 s |
| Instagram profile (all reels) | works for public accounts | – |
| Facebook (videos, reels, watch) | works for public videos; posts/groups need cookies | 1.9 s vs 2.2 s |
| Threads | works (yt-dlp has no Threads support) | 1.5 s |
| X / Twitter | works (syndication API, GraphQL fallback) | 0.5 s vs 1.5 s |
| Pinterest | works | 0.65 s vs 1.2 s |
| Vidio | works (premium/DRM excluded) | 0.4 s vs 1.0 s |
| XiaoHongShu | ported; the site often requires a fresh share link (`xsec_token`) or cookies | – |

Any other URL is handed to the `yt-dlp` executable (if installed) for
extraction only; the download itself still runs through rdlp's downloader.
Disable with `--no-fallback`.

## Install

Download a ready-made binary from the
[Releases](https://github.com/hasandotprayoga/rdlp/releases) page (macOS
Apple Silicon / Intel, Linux x86_64 static, Windows x86_64), unpack it and put
`rdlp` somewhere on `PATH`. From a terminal:

```sh
# macOS Apple Silicon; other targets: x86_64-apple-darwin,
# x86_64-unknown-linux-musl, x86_64-pc-windows-msvc (.zip)
curl -fsSLO https://github.com/hasandotprayoga/rdlp/releases/download/v0.3.0/rdlp-v0.3.0-aarch64-apple-darwin.tar.gz
tar -xzf rdlp-v0.3.0-aarch64-apple-darwin.tar.gz rdlp
sudo mv rdlp /usr/local/bin/
```

The binaries are not signed. On macOS, a file downloaded with a browser is
blocked by Gatekeeper; allow it with `xattr -d com.apple.quarantine rdlp`.

With Rust installed, from [crates.io](https://crates.io/crates/rdlp):

```sh
cargo install rdlp
```

As a library: `cargo add rdlp --no-default-features` (drops the CLI dependencies).

Needs `ffmpeg` on `PATH` to merge separate video/audio streams, and `deno`
(or node/bun) for YouTube's JavaScript challenges.

## CLI

```sh
rdlp URL                                   # best quality (bv*+ba/b)
rdlp -f 'bv*[height<=1080]+ba/b' URL       # cap at 1080p
rdlp -f 'b[ext=mp4]' URL                   # single mp4 file
rdlp -F URL                                # list formats
rdlp -J URL                                # JSON (yt-dlp schema)
rdlp -g URL                                # print direct URLs
rdlp -o '%(uploader)s/%(title)s.%(ext)s' URL
rdlp --cookies cookies.txt URL             # logged-in content
rdlp -N 16 URL                             # fixed 16 connections (default: auto 8-16)
rdlp https://www.instagram.com/USER/         # every reel of an Instagram account
rdlp --playlist-end 20 -o '%(channel)s/%(title)s [%(id)s].%(ext)s' \
     https://www.instagram.com/USER/reels/   # newest 20, in a folder per account
rdlp --parallel 5 URL1 URL2 URL3 ...       # process 5 URLs at a time (default 3)
```

Format selectors support `b`, `w`, `bv`, `ba`, `*` suffixes, extensions,
format ids, `+` merges, `/` fallbacks and filters such as `[height<=720]`,
`[ext=mp4]`, `[vcodec^=avc]`, `[filesize<50M]`, `[height<=?720]`.

## Library

```rust
let client = rdlp::Client::new(rdlp::Options::default())?;
let media = client.extract("https://youtu.be/dQw4w9WgXcQ").await?;
for info in media.into_entries() {
    let done = rdlp::download(&client, &info, &rdlp::DownloadOptions::default()).await?;
    println!("{} -> {} ({:?})", info.title, done.path.display(), done.download_time);
}
```

Use `default-features = false` to drop the CLI (clap) dependency.

## Design

- One async HTTP client (reqwest + rustls/ring, HTTP/2, connection reuse).
- Segmented downloads like a download manager (IDM, aria2): one segment per
  connection, and a connection that runs out of work takes over half of the
  largest remaining segment, so slow connections never hold up the end.
  Requests stay at most 10 MiB (YouTube throttles bigger ranges).
- Automatic connection count: starts with 8 and adds 4 at a time (up to 16)
  while that makes the download faster. A connection the server refuses or
  that stalls hands its range to the others. `-N 8` fixes the count.
- HLS segments fetched in parallel and written in order (AES-128
  supported); merges with `ffmpeg -c copy` (no re-encoding).
- Release build: LTO, single codegen unit, stripped, about 4.2 MB (yt-dlp_macos is 37 MB).
- Interrupted downloads resume: finished byte ranges are kept in a `.ctrl` file.

Adding a site: see [docs/EXTRACTOR_GUIDE.md](docs/EXTRACTOR_GUIDE.md).

## Releasing

Bump `version` in `Cargo.toml`, commit, then push a matching tag:

```sh
git tag v0.3.0 && git push origin v0.3.0
```

GitHub Actions (`.github/workflows/release.yml`) tests and builds every
platform and publishes the release with `SHA256SUMS.txt`. "Run workflow" in
the Actions tab builds without releasing.

## License

Unlicense, like yt-dlp (the extractors are ports of yt-dlp code).
