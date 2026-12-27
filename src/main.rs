use clap::Parser;

mod ui;
use futures_util::StreamExt;
use rdlp::{Client, DownloadOptions, Extracted, Info, Options};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

/// Fast, lightweight video downloader (yt-dlp compatible options).
#[derive(Parser, Debug)]
#[command(name = "rdlp", version, about)]
struct Cli {
    /// Video URLs, or an Instagram profile for all its reels
    #[arg(required = true)]
    urls: Vec<String>,

    /// Format selector, e.g. "bv*+ba/b", "b[height<=720]", "137+140"
    #[arg(short = 'f', long = "format", default_value = "bv*+ba/b")]
    format: String,

    /// Output filename template
    #[arg(short = 'o', long = "output", default_value = "%(title)s [%(id)s].%(ext)s")]
    output: String,

    /// Container for merged formats: mp4, mkv, webm
    #[arg(long = "merge-output-format")]
    merge_output_format: Option<String>,

    /// List available formats
    #[arg(short = 'F', long = "list-formats")]
    list_formats: bool,

    /// Print JSON info for the whole URL (playlist as one object)
    #[arg(short = 'J', long = "dump-single-json")]
    dump_single_json: bool,

    /// Print JSON info for each video, one per line
    #[arg(short = 'j', long = "dump-json")]
    dump_json: bool,

    /// Print the direct URL(s) of the selected format(s)
    #[arg(short = 'g', long = "get-url")]
    get_url: bool,

    /// Only take the first N items of a profile (newest first)
    #[arg(long = "playlist-end", value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    playlist_end: Option<u32>,

    /// Do not download anything
    #[arg(short = 's', long = "simulate")]
    simulate: bool,

    /// Netscape cookies.txt file
    #[arg(long = "cookies")]
    cookies: Option<PathBuf>,

    /// Proxy URL (http, https, socks5)
    #[arg(long = "proxy")]
    proxy: Option<String>,

    /// How many URLs to process at the same time
    #[arg(long = "parallel", default_value_t = 3, value_parser = clap::value_parser!(u16).range(1..=32))]
    parallel: u16,

    /// Parallel connections per file [default: auto, 8 growing up to 16
    /// while it helps]
    #[arg(short = 'N', long = "concurrent-fragments")]
    concurrency: Option<usize>,

    /// Bytes per HTTP range request (e.g. 10M)
    #[arg(long = "http-chunk-size", default_value = "10M")]
    chunk_size: String,

    /// Retries per request
    #[arg(short = 'R', long = "retries", default_value_t = 5)]
    retries: u32,

    /// Custom User-Agent
    #[arg(long = "user-agent")]
    user_agent: Option<String>,

    /// Overwrite existing files
    #[arg(long = "force-overwrites")]
    overwrite: bool,

    /// Never call yt-dlp, even for unsupported sites
    #[arg(long = "no-fallback")]
    no_fallback: bool,

    /// Path to the yt-dlp executable used as fallback
    #[arg(long = "yt-dlp-path")]
    ytdlp_path: Option<PathBuf>,

    /// Path to ffmpeg
    #[arg(long = "ffmpeg-location")]
    ffmpeg: Option<PathBuf>,

    /// Path to deno/node/bun (YouTube)
    #[arg(long = "js-runtime")]
    js_runtime: Option<PathBuf>,

    /// Quiet
    #[arg(short = 'q', long = "quiet")]
    quiet: bool,

    /// Debug output
    #[arg(short = 'v', long = "verbose")]
    verbose: bool,
}

fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let (n, m) = match s.chars().last()? {
        'k' | 'K' => (&s[..s.len() - 1], 1024),
        'm' | 'M' => (&s[..s.len() - 1], 1024 * 1024),
        'g' | 'G' => (&s[..s.len() - 1], 1024 * 1024 * 1024),
        _ => (s, 1),
    };
    n.parse::<f64>().ok().map(|n| (n * m as f64) as u64)
}

fn print_formats(info: &Info) {
    println!("[info] Available formats for {}:", info.id);
    println!("{:<24} {:<5} {:<11} {:>6} {:>10} {:>8}  {:<14} {:<14} NOTE", "ID", "EXT", "RESOLUTION", "FPS", "SIZE", "TBR", "VCODEC", "ACODEC");
    println!("{}", "-".repeat(110));
    for f in &info.formats {
        let size = f
            .filesize
            .map(|n| rdlp::utils::format_bytes(n as f64))
            .or_else(|| f.filesize_approx.map(|n| format!("~{}", rdlp::utils::format_bytes(n as f64))))
            .unwrap_or_default();
        let proto = if f.is_hls() { "m3u8" } else if f.is_fragmented() { "dash" } else { "" };
        println!(
            "{:<24} {:<5} {:<11} {:>6} {:>10} {:>8}  {:<14} {:<14} {} {}",
            truncate(&f.format_id, 24),
            f.ext(),
            f.resolution(),
            f.fps.map(|x| format!("{x:.0}")).unwrap_or_default(),
            size,
            f.tbr.map(|x| format!("{x:.0}k")).unwrap_or_default(),
            truncate(f.vcodec.as_deref().unwrap_or("unknown"), 14),
            truncate(f.acodec.as_deref().unwrap_or("unknown"), 14),
            proto,
            f.format_note.as_deref().unwrap_or(""),
        );
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n { s.to_string() } else { s.chars().take(n - 1).collect::<String>() + "…" }
}

async fn run(cli: Cli) -> Result<(), String> {
    let opts = Options {
        user_agent: cli.user_agent.clone().unwrap_or_else(|| rdlp::client::CHROME_UA.into()),
        cookies_file: cli.cookies.clone(),
        proxy: cli.proxy.clone(),
        verbose: cli.verbose,
        quiet: cli.quiet,
        concurrency: cli.concurrency.unwrap_or(8).max(1),
        max_concurrency: cli.concurrency.map_or(16, |n| n.max(1)),
        chunk_size: parse_size(&cli.chunk_size).ok_or("invalid --http-chunk-size")?,
        retries: cli.retries,
        playlist_end: cli.playlist_end.map(|n| n as usize),
        ytdlp_fallback: !cli.no_fallback,
        ytdlp_path: cli.ytdlp_path.clone(),
        ffmpeg_path: cli.ffmpeg.clone(),
        js_runtime: cli.js_runtime.clone(),
        ..Options::default()
    };
    let client = Client::new(opts).map_err(|e| e.to_string())?;
    let info_only = cli.list_formats || cli.dump_json || cli.dump_single_json || cli.get_url || cli.simulate;
    if info_only {
        return info_only_run(&client, &cli).await;
    }
    let started = Instant::now();
    let (urls, errors) = expand(&client, &cli).await;
    let parallel = (cli.parallel as usize).min(urls.len()).max(1);
    let ui = Arc::new(ui::Ui::new(cli.quiet, parallel > 1, urls.len()));
    for (url, e) in &errors {
        ui.error(None, url, e, cli.verbose);
    }
    let base = DownloadOptions {
        format: cli.format.clone(),
        output: cli.output.clone(),
        merge_output_format: cli.merge_output_format.clone(),
        overwrite: cli.overwrite,
        progress: None,
        on_event: None,
    };
    let results: Vec<Stats> = futures_util::stream::iter(urls.iter())
        .map(|url| job(&client, &cli, &base, &ui, url.as_str()))
        .buffer_unordered(parallel)
        .collect()
        .await;
    let st = results.into_iter().fold(Stats { failed: errors.len(), ..Stats::default() }, |a, b| Stats {
        ok: a.ok + b.ok,
        skipped: a.skipped + b.skipped,
        failed: a.failed + b.failed,
        bytes: a.bytes + b.bytes,
    });
    if !cli.quiet {
        ui.batch_summary(st.ok, st.skipped, st.failed, st.bytes, started.elapsed());
    }
    // errors were already shown by the UI; only the exit code is left
    if st.failed > 0 { Err(String::new()) } else { Ok(()) }
}

/// Replace profile URLs with the URLs of their posts, so that those download
/// in parallel like URLs given on the command line.
async fn expand(client: &Client, cli: &Cli) -> (Vec<String>, Vec<(String, rdlp::Error)>) {
    let (mut urls, mut errors) = (Vec::new(), Vec::new());
    for url in &cli.urls {
        let clean = rdlp::client::clean_url(url);
        if !rdlp::extractor::is_listing(&clean) {
            urls.push(url.clone());
            continue;
        }
        if !cli.quiet {
            eprintln!("Listing {clean} …");
        }
        match client.extract(&clean).await {
            Ok(x) => {
                let found: Vec<String> = x.into_entries().into_iter().filter_map(|i| i.webpage_url).collect();
                if !cli.quiet {
                    eprintln!("Found {} videos", found.len());
                }
                urls.extend(found);
            }
            Err(e) => errors.push((clean, e)),
        }
    }
    (urls, errors)
}

#[derive(Default)]
struct Stats {
    ok: usize,
    skipped: usize,
    failed: usize,
    bytes: u64,
}

/// Extract one URL and download every video in it.
async fn job(client: &Client, cli: &Cli, base: &DownloadOptions, ui: &Arc<ui::Ui>, url: &str) -> Stats {
    let mut st = Stats::default();
    let id = ui.start(url);
    let t0 = Instant::now();
    let extracted = match client.extract(url).await {
        Ok(x) => x,
        Err(e) => {
            ui.error(Some(id), &rdlp::client::clean_url(url), &e, cli.verbose);
            ui.job_done(id);
            st.failed += 1;
            return st;
        }
    };
    let extract_time = t0.elapsed();
    let entries = match extracted {
        Extracted::Video(i) => vec![i],
        Extracted::Playlist(p) => p.entries,
    };
    let dl = DownloadOptions {
        progress: Some({
            let ui = ui.clone();
            Arc::new(move |p: &rdlp::Progress| ui.progress(id, p))
        }),
        on_event: Some({
            let ui = ui.clone();
            Arc::new(move |e: &rdlp::Event| ui.event(id, e))
        }),
        ..base.clone()
    };
    // fetch time is shared by every item of a multi-video post
    let per_item = extract_time / entries.len().max(1) as u32;
    for info in entries {
        let res = async {
            let sel = rdlp::download::select_formats(client, &info, &dl.format)?;
            ui.header(id, &info, &sel);
            rdlp::download(client, &info, &dl).await
        }
        .await;
        match res {
            Ok(d) => {
                ui.summary(id, &d, per_item);
                if d.already_downloaded {
                    st.skipped += 1;
                } else {
                    st.ok += 1;
                    st.bytes += d.file_size;
                }
            }
            Err(e) => {
                ui.error(Some(id), &info.title, &e, cli.verbose);
                st.failed += 1;
            }
        }
    }
    ui.job_done(id);
    st
}

/// -F, -J, -j, -g, -s: print information in URL order, no downloads.
async fn info_only_run(client: &Client, cli: &Cli) -> Result<(), String> {
    let ui = ui::Ui::new(cli.quiet, false, cli.urls.len());
    let mut failed = 0;
    for url in &cli.urls {
        let mut extracted = match client.extract(url).await {
            Ok(x) => x,
            Err(e) => {
                ui.error(None, url, &e, cli.verbose);
                failed += 1;
                continue;
            }
        };
        if let Extracted::Playlist(p) = &mut extracted {
            let entries = std::mem::take(&mut p.entries);
            let mut resolved = futures_util::stream::iter(entries)
                .map(|i| async {
                    let what = i.webpage_url.clone().unwrap_or_default();
                    (what, client.resolve(i).await)
                })
                .buffered(cli.parallel as usize);
            while let Some((what, r)) = resolved.next().await {
                match r {
                    Ok(v) => p.entries.extend(v),
                    Err(e) => {
                        ui.error(None, &what, &e, cli.verbose);
                        failed += 1;
                    }
                }
            }
        }
        if cli.dump_single_json {
            println!("{}", serde_json::to_string(&extracted).unwrap_or_default());
            continue;
        }
        let entries = match extracted {
            Extracted::Video(i) => vec![i],
            Extracted::Playlist(p) => p.entries,
        };
        for mut info in entries {
            if cli.list_formats {
                print_formats(&info);
                continue;
            }
            let sel = match rdlp::download::select_formats(client, &info, &cli.format) {
                Ok(s) => s,
                Err(e) => {
                    ui.error(None, &info.title, &e, cli.verbose);
                    failed += 1;
                    continue;
                }
            };
            if cli.get_url {
                for f in &sel {
                    println!("{}", f.url);
                }
            }
            if cli.dump_json {
                info.requested_formats = sel;
                println!("{}", serde_json::to_string(&info).unwrap_or_default());
            }
        }
    }
    if failed > 0 { Err(String::new()) } else { Ok(()) }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
    match rt.block_on(run(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("{e}");
            }
            ExitCode::FAILURE
        }
    }
}
