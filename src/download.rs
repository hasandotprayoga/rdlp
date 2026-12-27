//! Downloaders: parallel ranged HTTP, HLS and fragment lists, then ffmpeg merge.

use crate::client::Client;
use crate::error::{Error, Result};
use crate::format;
use crate::hls::{self, Segment};
use crate::info::{Format, Info};
use futures_util::{StreamExt, stream};
use reqwest::RequestBuilder;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

/// Progress snapshot passed to the callback (~5 times per second).
#[derive(Debug, Clone)]
pub struct Progress {
    /// Bytes on disk so far (including bytes kept from a resumed attempt).
    pub downloaded: u64,
    /// Expected size (exact for HTTP, estimated while an HLS download runs).
    pub total: Option<u64>,
    /// Current speed in bytes/second (moving window of ~3 s).
    pub speed: f64,
    /// Average speed since this download started (bytes/second).
    pub avg_speed: f64,
    pub elapsed: Duration,
    /// Seconds left at the current speed.
    pub eta: Option<f64>,
    /// Format id(s), e.g. `137+140`.
    pub label: String,
    pub finished: bool,
}

pub type ProgressFn = Arc<dyn Fn(&Progress) + Send + Sync>;

/// Things that happen around the transfer itself.
#[derive(Debug, Clone)]
pub enum Event {
    /// The output file exists; nothing was downloaded.
    AlreadyDownloaded(PathBuf),
    /// A format's URL is not valid yet (YouTube pre-roll); waiting `secs`.
    Waiting { format_id: String, secs: u64 },
    /// A previous partial download is being continued.
    Resuming { bytes: u64 },
    /// Merging video + audio into this file with ffmpeg.
    Merging(PathBuf),
    /// Converting MPEG-TS (HLS) into this file with ffmpeg.
    Remuxing(PathBuf),
}

pub type EventFn = Arc<dyn Fn(&Event) + Send + Sync>;

#[derive(Clone)]
pub struct DownloadOptions {
    /// Format selector, default `bv*+ba/b`.
    pub format: String,
    /// Output template, default `%(title)s [%(id)s].%(ext)s`.
    pub output: String,
    /// Force merge container (`mp4`, `mkv`, `webm`).
    pub merge_output_format: Option<String>,
    pub overwrite: bool,
    pub progress: Option<ProgressFn>,
    pub on_event: Option<EventFn>,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            format: "bv*+ba/b".into(),
            output: "%(title)s [%(id)s].%(ext)s".into(),
            merge_output_format: None,
            overwrite: false,
            progress: None,
            on_event: None,
        }
    }
}

impl DownloadOptions {
    fn emit(&self, e: Event) {
        if let Some(cb) = &self.on_event {
            cb(&e);
        }
    }
}

/// Result of [`download`].
#[derive(Debug, Clone)]
pub struct Downloaded {
    pub path: PathBuf,
    /// Formats that make up the file.
    pub formats: Vec<Format>,
    /// Size of the final file.
    pub file_size: u64,
    /// Bytes transferred over the network in this run.
    pub downloaded_bytes: u64,
    /// Bytes reused from an earlier interrupted run.
    pub resumed_bytes: u64,
    pub download_time: Duration,
    /// Time spent in ffmpeg (merge / remux).
    pub postprocess_time: Duration,
    /// Fastest speed seen (bytes/second, ~3 s window).
    pub peak_speed: f64,
    /// True when the file already existed and nothing was done.
    pub already_downloaded: bool,
}

/// Pick formats for `info` (handles "no ffmpeg" by falling back to single files).
pub fn select_formats(client: &Client, info: &Info, spec: &str) -> Result<Vec<Format>> {
    let sel = format::select(&info.formats, spec)?;
    if sel.len() > 1 && client.ffmpeg().is_none() {
        client.warn("ffmpeg not found; downloading the best single-file format instead of merging");
        return format::select(&info.formats, "b/b*");
    }
    Ok(sel)
}

/// Final output path for `info` with the selected formats.
pub fn output_path(info: &Info, selected: &[Format], opts: &DownloadOptions) -> PathBuf {
    let ext = if selected.len() > 1 {
        opts.merge_output_format.clone().unwrap_or_else(|| format::merge_ext(selected).into())
    } else {
        let f = &selected[0];
        match f.ext() {
            "m3u8" | "ts" if f.is_hls() => "mp4".into(),
            e => e.to_string(),
        }
    };
    PathBuf::from(crate::template::render(&opts.output, info, selected, &ext))
}

/// Download one media item.
pub async fn download(client: &Client, info: &Info, opts: &DownloadOptions) -> Result<Downloaded> {
    let resolved;
    let info = if info.link {
        resolved = client.resolve(info.clone()).await?;
        resolved.first().ok_or_else(|| Error::Other(format!("no video found for {}", info.id)))?
    } else {
        info
    };
    let selected = select_formats(client, info, &opts.format)?;
    let out = output_path(info, &selected, opts);
    if out.exists() && !opts.overwrite {
        opts.emit(Event::AlreadyDownloaded(out.clone()));
        let file_size = tokio::fs::metadata(&out).await.map(|m| m.len()).unwrap_or(0);
        return Ok(Downloaded {
            path: out,
            formats: selected,
            file_size,
            downloaded_bytes: 0,
            resumed_bytes: 0,
            download_time: Duration::ZERO,
            postprocess_time: Duration::ZERO,
            peak_speed: 0.0,
            already_downloaded: true,
        });
    }
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(dir).await?;
    }
    let label = selected.iter().map(|f| f.format_id.as_str()).collect::<Vec<_>>().join("+");
    let rep = Reporter::start(label, selected.len(), opts.progress.clone());
    let res = download_selected(client, &selected, &out, &rep, opts).await;
    rep.finish().await;
    let post = res?;
    let stats = rep.stats();
    let file_size = tokio::fs::metadata(&out).await.map(|m| m.len()).unwrap_or(0);
    Ok(Downloaded {
        path: out,
        formats: selected,
        file_size,
        downloaded_bytes: stats.0,
        resumed_bytes: stats.1,
        download_time: stats.2,
        postprocess_time: post,
        peak_speed: stats.3,
        already_downloaded: false,
    })
}

/// Returns the time spent post-processing.
async fn download_selected(client: &Client, selected: &[Format], out: &Path, rep: &Arc<Reporter>, opts: &DownloadOptions) -> Result<Duration> {
    if selected.len() == 1 {
        let tmp = with_suffix(out, "part");
        let fixup = fetch_format(client, &selected[0], &tmp, &rep.tracker(0), opts).await?;
        rep.finish().await;
        let t0 = Instant::now();
        if fixup {
            opts.emit(Event::Remuxing(out.to_path_buf()));
            remux(client, &tmp, out).await?;
            let _ = tokio::fs::remove_file(&tmp).await;
        } else {
            tokio::fs::rename(&tmp, out).await?;
        }
        return Ok(t0.elapsed());
    }
    // Download all parts concurrently, then merge.
    let parts: Vec<PathBuf> = selected.iter().map(|f| with_suffix(out, &format!("f{}.{}", sanitize_id(&f.format_id), f.ext()))).collect();
    let jobs = selected.iter().zip(&parts).enumerate().map(|(i, (f, p))| {
        let t = rep.tracker(i);
        async move { fetch_format(client, f, p, &t, opts).await }
    });
    for r in futures_util::future::join_all(jobs).await {
        r?;
    }
    rep.finish().await;
    let t0 = Instant::now();
    opts.emit(Event::Merging(out.to_path_buf()));
    merge(client, &parts, out).await?;
    for p in &parts {
        let _ = tokio::fs::remove_file(p).await;
    }
    Ok(t0.elapsed())
}

fn sanitize_id(id: &str) -> String {
    id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect()
}

fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".");
    s.push(suffix);
    PathBuf::from(s)
}

/// Download a single format to `path`. Returns true when the result is
/// MPEG-TS that should be remuxed into the target container.
pub async fn download_format(client: &Client, f: &Format, path: &Path, opts: &DownloadOptions) -> Result<bool> {
    let rep = Reporter::start(f.format_id.clone(), 1, opts.progress.clone());
    let r = fetch_format(client, f, path, &rep.tracker(0), opts).await;
    rep.finish().await;
    r
}

async fn fetch_format(client: &Client, f: &Format, path: &Path, tracker: &Tracker, opts: &DownloadOptions) -> Result<bool> {
    if let Some(at) = f.available_at {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        if at > now {
            opts.emit(Event::Waiting { format_id: f.format_id.clone(), secs: (at - now) as u64 });
            tokio::time::sleep(Duration::from_secs((at - now) as u64)).await;
        }
    }
    if f.is_hls() {
        download_hls(client, f, path, tracker).await
    } else if f.is_fragmented() {
        let base = f.fragment_base_url.clone().unwrap_or_default();
        let segs = f
            .fragments
            .iter()
            .enumerate()
            .map(|(i, fr)| Segment {
                url: fr.url.clone().unwrap_or_else(|| crate::utils::urljoin(&base, fr.path.as_deref().unwrap_or(""))),
                seq: i as u64,
                ..Default::default()
            })
            .collect();
        download_segments(client, f, None, segs, path, tracker).await.map(|_| false)
    } else {
        download_http(client, f, path, tracker, opts).await.map(|_| false)
    }
}

fn apply_headers(mut req: RequestBuilder, f: &Format) -> RequestBuilder {
    for (k, v) in &f.http_headers {
        req = req.header(k, v);
    }
    req
}

// --------------------------------------------------------------------------
// progress

/// Aggregates progress of all parts of one download into one report.
pub(crate) struct Reporter {
    done: AtomicU64,
    /// bytes reused from a previous run (not counted for speed)
    resumed: AtomicU64,
    totals: std::sync::Mutex<Vec<u64>>,
    start: Instant,
    /// download time and peak speed, frozen at finish
    end: std::sync::Mutex<Option<(Duration, f64)>>,
    peak: std::sync::Mutex<f64>,
    stop: tokio::sync::Notify,
    handle: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Reporter {
    fn start(label: String, parts: usize, cb: Option<ProgressFn>) -> Arc<Self> {
        let rep = Arc::new(Self {
            done: AtomicU64::new(0),
            resumed: AtomicU64::new(0),
            totals: std::sync::Mutex::new(vec![0; parts]),
            start: Instant::now(),
            end: std::sync::Mutex::new(None),
            peak: std::sync::Mutex::new(0.0),
            stop: tokio::sync::Notify::new(),
            handle: std::sync::Mutex::new(None),
        });
        let r = rep.clone();
        let h = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(200));
            let mut window: std::collections::VecDeque<(Instant, u64)> = std::collections::VecDeque::new();
            let mut speed = 0.0f64;
            loop {
                let finished = tokio::select! {
                    _ = tick.tick() => false,
                    _ = r.stop.notified() => true,
                };
                let now = Instant::now();
                let downloaded = r.done.load(Ordering::Relaxed);
                let fresh = downloaded.saturating_sub(r.resumed.load(Ordering::Relaxed));
                window.push_back((now, fresh));
                while window.len() > 2 && now.duration_since(window[0].0) > Duration::from_secs(3) {
                    window.pop_front();
                }
                let (t0, b0) = window[0];
                let dt = now.duration_since(t0).as_secs_f64();
                if dt > 0.3 {
                    let inst = fresh.saturating_sub(b0) as f64 / dt;
                    // light smoothing keeps the ETA from jumping around
                    speed = if speed == 0.0 { inst } else { speed * 0.6 + inst * 0.4 };
                    let mut p = r.peak.lock().unwrap();
                    if inst > *p && dt >= 1.0 {
                        *p = inst;
                    }
                }
                let elapsed = r.start.elapsed();
                let avg_speed = fresh as f64 / elapsed.as_secs_f64().max(0.001);
                let total = Some(r.totals.lock().unwrap().iter().sum::<u64>()).filter(|n| *n > 0).map(|t| t.max(downloaded));
                let rate = if speed > 0.0 { speed } else { avg_speed };
                let eta = total.filter(|_| rate > 0.0).map(|t| t.saturating_sub(downloaded) as f64 / rate);
                if let Some(cb) = &cb {
                    cb(&Progress { downloaded, total, speed: rate, avg_speed, elapsed, eta, label: label.clone(), finished });
                }
                if finished {
                    let peak = (*r.peak.lock().unwrap()).max(avg_speed);
                    *r.end.lock().unwrap() = Some((elapsed, peak));
                    break;
                }
            }
        });
        *rep.handle.lock().unwrap() = Some(h);
        rep
    }

    fn tracker(self: &Arc<Self>, idx: usize) -> Tracker {
        Tracker { rep: self.clone(), idx }
    }

    /// Stop reporting (emits the final progress). Idempotent.
    async fn finish(&self) {
        let h = self.handle.lock().unwrap().take();
        if let Some(h) = h {
            self.stop.notify_one();
            let _ = h.await;
        }
    }

    /// (network bytes, resumed bytes, download time, peak speed)
    fn stats(&self) -> (u64, u64, Duration, f64) {
        let resumed = self.resumed.load(Ordering::Relaxed);
        let net = self.done.load(Ordering::Relaxed).saturating_sub(resumed);
        let (time, peak) = self.end.lock().unwrap().unwrap_or((self.start.elapsed(), 0.0));
        (net, resumed, time, peak)
    }
}

/// Per-part progress handle.
pub(crate) struct Tracker {
    rep: Arc<Reporter>,
    idx: usize,
}

impl Tracker {
    fn add(&self, n: u64) {
        self.rep.done.fetch_add(n, Ordering::Relaxed);
    }
    /// Bytes already on disk from an earlier run.
    fn add_resumed(&self, n: u64) {
        self.rep.done.fetch_add(n, Ordering::Relaxed);
        self.rep.resumed.fetch_add(n, Ordering::Relaxed);
    }
    fn set_total(&self, n: u64) {
        self.rep.totals.lock().unwrap()[self.idx] = n;
    }
}

// --------------------------------------------------------------------------
// plain HTTP with parallel ranges

async fn backoff(attempt: u32) {
    tokio::time::sleep(Duration::from_millis(300 * 2u64.pow(attempt.min(5)))).await;
}

fn parse_content_range_total(v: &str) -> Option<u64> {
    v.rsplit('/').next()?.trim().parse().ok()
}

/// Segmented download in the style of download managers (IDM, aria2):
///
/// * the file is split into segments, one per connection; a connection that
///   runs out of work takes over the second half of the largest remaining
///   segment, so every connection stays busy until the very end;
/// * each request asks for at most `chunk_size` bytes (YouTube throttles
///   larger ranges) and connections are reused;
/// * connections are added while that makes the download faster, up to
///   `max_concurrency`; a connection that keeps failing (server limits,
///   stalls) hands its range to the others instead of failing everything;
/// * finished byte ranges go to a `.ctrl` file so an interrupted download
///   continues where it stopped.
async fn download_http(client: &Client, f: &Format, path: &Path, t: &Tracker, opts: &DownloadOptions) -> Result<()> {
    let o = client.options();
    let chunk = o.chunk_size.max(256 * 1024);
    let first_end = chunk - 1;

    // Probe with the first request.
    let mut attempt = 0;
    let resp = loop {
        let req = apply_headers(client.get(&f.url), f).header("range", format!("bytes=0-{first_end}"));
        match client.send(req).await {
            Ok(r) => break r,
            Err(e) if attempt < o.retries && retryable(&e) => {
                client.debug(&format!("retry {attempt}: {e}"));
                attempt += 1;
                backoff(attempt).await;
            }
            Err(e) => return Err(e),
        }
    };
    let ranged = resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
    let total = if ranged {
        resp.headers().get("content-range").and_then(|v| v.to_str().ok()).and_then(parse_content_range_total)
    } else {
        resp.content_length()
    };
    if let Some(n) = total.or(f.filesize) {
        t.set_total(n);
    }

    let min_split = MIN_SPLIT;
    if !ranged || total.is_none_or(|n| n <= min_split.max(first_end + 1)) {
        // Single stream.
        let mut file = tokio::fs::File::create(path).await?;
        let mut body = resp.bytes_stream();
        while let Some(b) = body.next().await {
            let b = b?;
            t.add(b.len() as u64);
            file.write_all(&b).await?;
        }
        file.flush().await?;
        return Ok(());
    }
    let total = total.unwrap();

    // Resume state.
    let ctrl = with_suffix(path, "ctrl");
    let done = load_ctrl(&ctrl, total).filter(|_| path.exists());
    let resuming = done.is_some();
    let done = done.unwrap_or_default();
    let file = std::fs::OpenOptions::new().create(true).write(true).truncate(!resuming).open(path)?;
    file.set_len(total)?;
    let have: u64 = done.iter().map(|(s, e)| e + 1 - s).sum();
    if resuming && have > 0 {
        client.debug(&format!("resuming: {have}/{total} bytes already downloaded"));
        opts.emit(Event::Resuming { bytes: have });
    }
    t.add_resumed(have);

    let work = Work::new(gaps(&done, total), done, min_split);
    let ctx = Ctx { client, f, file: &file, work: &work, t, chunk, ctrl: &ctrl, total, bytes: AtomicU64::new(0) };
    // the probe response is the first request of the segment starting at 0
    let pre = work.queue.lock().unwrap().front().is_some_and(|(s, _)| *s == 0).then_some(resp);

    let start = o.concurrency.max(1);
    let max = o.max_concurrency.max(start);
    let gate = tokio::sync::Semaphore::new(start);
    let mut pre = pre;
    let workers = (0..max).map(|i| {
        let pre = if i == 0 { pre.take() } else { None };
        let (ctx, gate) = (&ctx, &gate);
        async move {
            // extra connections wait until the controller lets them in
            let Ok(_permit) = gate.acquire().await else { return Ok(()) };
            let r = ctx.worker(pre).await;
            // nothing left to split: wake waiting workers so they can exit
            gate.close();
            r
        }
    });
    let all = futures_util::future::try_join_all(workers);
    let grow = async {
        if max > start {
            grow_connections(&ctx, &gate, start, max).await;
        }
        std::future::pending::<()>().await
    };
    tokio::select! {
        r = all => { r?; }
        _ = grow => unreachable!(),
    }

    // Anything an extra connection handed back after the others had finished.
    let left = gaps(&work.done.lock().unwrap(), total);
    if !left.is_empty() {
        client.debug(&format!("{} range(s) left over, finishing them", left.len()));
        *work.queue.lock().unwrap() = left.into();
        ctx.worker(None).await?;
    }
    if !gaps(&work.done.lock().unwrap(), total).is_empty() {
        return Err(Error::Other("download incomplete".into()));
    }
    let _ = std::fs::remove_file(&ctrl);
    Ok(())
}

/// Do not split a segment with less than this left.
const MIN_SPLIT: u64 = 1024 * 1024;

/// Add connections while they speed the download up.
async fn grow_connections(ctx: &Ctx<'_>, gate: &tokio::sync::Semaphore, start: usize, max: usize) {
    const STEP: usize = 4;
    let window = Duration::from_secs(2);
    let rate = |prev: &mut (Instant, u64)| {
        let now = (Instant::now(), ctx.bytes.load(Ordering::Relaxed));
        let r = (now.1 - prev.1) as f64 / now.0.duration_since(prev.0).as_secs_f64().max(0.001);
        *prev = now;
        r
    };
    let mut mark = (Instant::now(), 0);
    tokio::time::sleep(window).await; // let TCP ramp up
    let mut best = rate(&mut mark);
    let mut n = start;
    while n < max && !gate.is_closed() && !ctx.work.no_grow.load(Ordering::Relaxed) {
        // not worth it for the last couple of seconds
        let left = ctx.total.saturating_sub(ctx.work.done_bytes());
        if best <= 0.0 || (left as f64) < best * 4.0 {
            break;
        }
        let add = STEP.min(max - n);
        gate.add_permits(add);
        n += add;
        tokio::time::sleep(window).await;
        let r = rate(&mut mark);
        ctx.client.debug(&format!("connections {}: {:.1} -> {:.1} MiB/s", n, best / 1048576.0, r / 1048576.0));
        if r < best * 1.10 {
            break; // the line (or the server) is the limit
        }
        best = r;
    }
}

struct Ctx<'a> {
    client: &'a Client,
    f: &'a Format,
    file: &'a std::fs::File,
    work: &'a Work,
    t: &'a Tracker,
    chunk: u64,
    ctrl: &'a Path,
    total: u64,
    /// bytes fetched by this download (for connection scaling)
    bytes: AtomicU64,
}

/// A byte range being fetched by one connection. `pos` is the next byte to
/// claim, `end` is inclusive and may shrink when another connection takes
/// over the tail.
struct Seg {
    st: std::sync::Mutex<(u64, u64)>,
}

struct Work {
    queue: std::sync::Mutex<std::collections::VecDeque<(u64, u64)>>,
    active: std::sync::Mutex<Vec<Arc<Seg>>>,
    /// finished ranges, sorted and merged, inclusive
    done: std::sync::Mutex<Vec<(u64, u64)>>,
    min_split: u64,
    no_grow: std::sync::atomic::AtomicBool,
    /// connections currently running
    alive: std::sync::atomic::AtomicUsize,
}

impl Work {
    fn new(gaps: Vec<(u64, u64)>, done: Vec<(u64, u64)>, min_split: u64) -> Self {
        Self {
            queue: std::sync::Mutex::new(gaps.into()),
            active: std::sync::Mutex::new(Vec::new()),
            done: std::sync::Mutex::new(done),
            min_split,
            no_grow: Default::default(),
            alive: Default::default(),
        }
    }

    /// Next range to fetch: a queued one, else the second half of the
    /// largest active segment.
    fn next(&self) -> Option<Arc<Seg>> {
        if let Some((s, e)) = self.queue.lock().unwrap().pop_front() {
            let seg = Arc::new(Seg { st: std::sync::Mutex::new((s, e)) });
            self.active.lock().unwrap().push(seg.clone());
            return Some(seg);
        }
        let mut active = self.active.lock().unwrap();
        let mut best: Option<(u64, Arc<Seg>)> = None;
        for seg in active.iter() {
            let (p, e) = *seg.st.lock().unwrap();
            let rem = (e + 1).saturating_sub(p);
            if best.as_ref().is_none_or(|(r, _)| rem > *r) {
                best = Some((rem, seg.clone()));
            }
        }
        let (_, seg) = best?;
        let mut st = seg.st.lock().unwrap();
        let rem = (st.1 + 1).saturating_sub(st.0);
        if rem < self.min_split {
            return None;
        }
        let mid = st.0 + rem / 2;
        let new = Arc::new(Seg { st: std::sync::Mutex::new((mid, st.1)) });
        st.1 = mid - 1;
        drop(st);
        active.push(new.clone());
        Some(new)
    }

    fn retire(&self, seg: &Arc<Seg>) {
        self.active.lock().unwrap().retain(|s| !Arc::ptr_eq(s, seg));
    }

    /// Record `start..=end` as finished; returns a snapshot for the ctrl file.
    fn mark(&self, start: u64, end: u64) -> Vec<(u64, u64)> {
        let mut d = self.done.lock().unwrap();
        d.push((start, end));
        d.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(d.len());
        for &(s, e) in d.iter() {
            match merged.last_mut() {
                Some(last) if s <= last.1 + 1 => last.1 = last.1.max(e),
                _ => merged.push((s, e)),
            }
        }
        *d = merged;
        d.clone()
    }

    fn done_bytes(&self) -> u64 {
        self.done.lock().unwrap().iter().map(|(s, e)| e + 1 - s).sum()
    }
}

/// Ranges of `0..total` not covered by `done` (sorted, merged).
fn gaps(done: &[(u64, u64)], total: u64) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    let mut pos = 0;
    for &(s, e) in done {
        if s > pos {
            out.push((pos, s - 1));
        }
        pos = pos.max(e + 1);
    }
    if pos < total {
        out.push((pos, total - 1));
    }
    out
}

impl Ctx<'_> {
    /// One connection: fetch segments until there is nothing left to split.
    /// When this connection keeps failing while others still work, it hands
    /// its range back and stops instead of failing the whole download (the
    /// server may limit connections, or this one may be stuck).
    async fn worker(&self, mut pre: Option<reqwest::Response>) -> Result<()> {
        self.work.alive.fetch_add(1, Ordering::SeqCst);
        let r = async {
            while let Some(seg) = self.work.next() {
                let res = self.fetch_seg(&seg, &mut pre).await;
                self.work.retire(&seg);
                if let Err(e) = res {
                    let others = self.work.alive.load(Ordering::SeqCst) > 1;
                    if others && (retryable(&e) || matches!(e, Error::Status { status: 403, .. }) || e.to_string().contains("range")) {
                        let (p, end) = *seg.st.lock().unwrap();
                        if p <= end {
                            self.work.queue.lock().unwrap().push_back((p, end));
                        }
                        self.work.no_grow.store(true, Ordering::Relaxed);
                        self.client.debug(&format!("dropping a connection ({e}); its range goes to the others"));
                        return Ok(());
                    }
                    return Err(e);
                }
            }
            Ok(())
        }
        .await;
        self.work.alive.fetch_sub(1, Ordering::SeqCst);
        r
    }

    async fn fetch_seg(&self, seg: &Seg, pre: &mut Option<reqwest::Response>) -> Result<()> {
        let retries = self.client.options().retries;
        let mut attempt = 0;
        loop {
            let (pos, end) = *seg.st.lock().unwrap();
            if pos > end {
                return Ok(());
            }
            let req_end = end.min(pos + self.chunk - 1);
            let start = pos;
            let res = self.request(seg, req_end, pre.take().filter(|_| pos == 0)).await;
            let after = seg.st.lock().unwrap().0;
            if after > start {
                let snapshot = self.work.mark(start, after - 1);
                save_ctrl(self.ctrl, self.total, &snapshot)?;
                attempt = 0;
            }
            match res {
                Ok(()) => {}
                Err(e) if attempt < retries && retryable(&e) => {
                    attempt += 1;
                    self.client.debug(&format!("range {after}-{req_end} retry {attempt}: {e}"));
                    backoff(attempt).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// One HTTP request for `pos..=req_end` of `seg` (or less, when the
    /// segment's end shrinks meanwhile).
    async fn request(&self, seg: &Seg, req_end: u64, pre: Option<reqwest::Response>) -> Result<()> {
        let resp = match pre {
            Some(r) => r,
            None => {
                let pos = seg.st.lock().unwrap().0;
                let req = apply_headers(self.client.get(&self.f.url), self.f).header("range", format!("bytes={pos}-{req_end}"));
                let r = self.client.send(req).await?;
                if r.status() != reqwest::StatusCode::PARTIAL_CONTENT {
                    return Err(Error::Other("server ignored range request".into()));
                }
                r
            }
        };
        let mut body = resp.bytes_stream();
        while let Some(b) = body.next().await {
            let b = b?;
            // claim the bytes under the lock, write outside it
            let (off, take) = {
                let mut st = seg.st.lock().unwrap();
                let stop = st.1.min(req_end);
                if st.0 > stop {
                    break;
                }
                let take = (b.len() as u64).min(stop + 1 - st.0);
                let off = st.0;
                st.0 += take;
                (off, take as usize)
            };
            write_at(self.file, &b[..take], off)?;
            self.t.add(take as u64);
            self.bytes.fetch_add(take as u64, Ordering::Relaxed);
            if take < b.len() {
                break; // another connection took over the rest
            }
        }
        Ok(())
    }
}

/// Control file: `v2 <total> <start>-<end> ...` (finished ranges).
fn load_ctrl(path: &Path, total: u64) -> Option<Vec<(u64, u64)>> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut it = text.split_whitespace();
    if it.next()? != "v2" || it.next()?.parse::<u64>().ok()? != total {
        return None;
    }
    it.map(|r| {
        let (s, e) = r.split_once('-')?;
        let (s, e) = (s.parse().ok()?, e.parse().ok()?);
        (s <= e && e < total).then_some((s, e))
    })
    .collect()
}

fn save_ctrl(path: &Path, total: u64, done: &[(u64, u64)]) -> Result<()> {
    let mut s = format!("v2 {total}");
    for (a, b) in done {
        s.push_str(&format!(" {a}-{b}"));
    }
    std::fs::write(path, s)?;
    Ok(())
}

fn retryable(e: &Error) -> bool {
    match e {
        Error::Http(_) | Error::Io(_) => true,
        Error::Status { status, .. } => *status >= 500 || *status == 429 || *status == 408,
        _ => false,
    }
}

#[cfg(unix)]
fn write_at(file: &std::fs::File, buf: &[u8], off: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buf, off)
}

#[cfg(windows)]
fn write_at(file: &std::fs::File, mut buf: &[u8], mut off: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_write(buf, off)?;
        buf = &buf[n..];
        off += n as u64;
    }
    Ok(())
}

// --------------------------------------------------------------------------
// HLS / fragments

async fn download_hls(client: &Client, f: &Format, path: &Path, t: &Tracker) -> Result<bool> {
    let mut url = f.url.clone();
    let mut text = client.text(apply_headers(client.get(&url), f)).await?;
    if text.contains("#EXT-X-STREAM-INF") {
        // master given: take the best variant
        let best = hls::formats_from_master(&text, &url, "hls", &f.http_headers)
            .into_iter()
            .filter(|x| x.has_video())
            .max_by(format::compare)
            .ok_or_else(|| Error::Other("empty HLS master playlist".into()))?;
        url = best.url;
        text = client.text(apply_headers(client.get(&url), f)).await?;
    }
    let pl = hls::parse_media(&text, &url).map_err(Error::Other)?;
    if !text.contains("#EXT-X-ENDLIST") {
        client.debug("live HLS playlist: downloading the segments currently listed");
    }
    let is_ts = !pl.is_fmp4;
    download_segments(client, f, pl.init, pl.segments, path, t).await?;
    Ok(is_ts)
}

async fn fetch_segment(client: &Client, f: &Format, s: &Segment, keys: &tokio::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>) -> Result<Vec<u8>> {
    let o = client.options();
    let mut attempt = 0;
    let data = loop {
        let mut req = apply_headers(client.get(&s.url), f);
        if let Some((start, len)) = s.byterange {
            req = req.header("range", format!("bytes={}-{}", start, start + len - 1));
        }
        let r: Result<Vec<u8>> = async { Ok(client.send(req).await?.bytes().await?.to_vec()) }.await;
        match r {
            Ok(d) => break d,
            Err(e) if attempt < o.retries && retryable(&e) => {
                attempt += 1;
                backoff(attempt).await;
            }
            Err(e) => return Err(e),
        }
    };
    let Some(key) = &s.key else { return Ok(data) };
    let k = {
        let mut cache = keys.lock().await;
        match cache.get(&key.uri) {
            Some(k) => k.clone(),
            None => {
                let k = client.send(apply_headers(client.get(&key.uri), f)).await?.bytes().await?.to_vec();
                cache.insert(key.uri.clone(), k.clone());
                k
            }
        }
    };
    let iv = key.iv.unwrap_or_else(|| {
        let mut iv = [0u8; 16];
        iv[8..].copy_from_slice(&s.seq.to_be_bytes());
        iv
    });
    decrypt_aes128(&k, &iv, data)
}

fn decrypt_aes128(key: &[u8], iv: &[u8; 16], mut data: Vec<u8>) -> Result<Vec<u8>> {
    use aes::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
    let dec = cbc::Decryptor::<aes::Aes128>::new_from_slices(key, iv).map_err(|_| Error::Other("bad HLS key".into()))?;
    let n = dec.decrypt_padded::<Pkcs7>(&mut data).map_err(|_| Error::Other("HLS decryption failed".into()))?.len();
    data.truncate(n);
    Ok(data)
}

async fn download_segments(client: &Client, f: &Format, init: Option<Segment>, segs: Vec<Segment>, path: &Path, t: &Tracker) -> Result<()> {
    let keys = tokio::sync::Mutex::new(std::collections::HashMap::new());
    let mut file = tokio::fs::File::create(path).await?;
    if let Some(init) = init {
        let d = fetch_segment(client, f, &init, &keys).await?;
        t.add(d.len() as u64);
        file.write_all(&d).await?;
    }
    let n = segs.len() as u64;
    let est = Arc::new(AtomicU64::new(0));
    let mut stream = stream::iter(segs.iter().map(|s| fetch_segment(client, f, s, &keys))).buffered(client.options().concurrency.max(1));
    let mut i = 0u64;
    while let Some(d) = stream.next().await {
        let d = d?;
        i += 1;
        t.add(d.len() as u64);
        // estimate total from average segment size
        let done = est.fetch_add(d.len() as u64, Ordering::Relaxed) + d.len() as u64;
        t.set_total(done / i * n);
        file.write_all(&d).await?;
    }
    file.flush().await?;
    Ok(())
}

// --------------------------------------------------------------------------
// ffmpeg

async fn run_ffmpeg(client: &Client, args: &[&std::ffi::OsStr]) -> Result<()> {
    let ffmpeg = client.ffmpeg().ok_or_else(|| Error::Ffmpeg("ffmpeg not found in PATH".into()))?;
    let out = tokio::process::Command::new(ffmpeg)
        .args(["-y", "-hide_banner", "-loglevel", "error", "-nostdin"])
        .args(args)
        .output()
        .await?;
    if !out.status.success() {
        return Err(Error::Ffmpeg(String::from_utf8_lossy(&out.stderr).trim().to_string()));
    }
    Ok(())
}

fn faststart(out: &Path) -> bool {
    matches!(out.extension().and_then(|e| e.to_str()), Some("mp4" | "m4a" | "mov"))
}

/// Merge downloaded parts (first = video) into `out` without re-encoding.
pub async fn merge(client: &Client, parts: &[PathBuf], out: &Path) -> Result<()> {
    let tmp = with_suffix(out, "temp").with_extension(out.extension().unwrap_or_default());
    let mut args: Vec<std::ffi::OsString> = Vec::new();
    for p in parts {
        args.push("-i".into());
        args.push(p.into());
    }
    args.extend(["-c".into(), "copy".into(), "-map".into(), "0:v:0?".into()]);
    for i in 0..parts.len() {
        args.push("-map".into());
        args.push(format!("{i}:a:0?").into());
    }
    if faststart(out) {
        args.extend(["-movflags".into(), "+faststart".into()]);
    }
    args.push(tmp.clone().into());
    let refs: Vec<&std::ffi::OsStr> = args.iter().map(|a| a.as_os_str()).collect();
    run_ffmpeg(client, &refs).await?;
    tokio::fs::rename(&tmp, out).await?;
    Ok(())
}

/// Remux MPEG-TS (from HLS) into the container implied by `out`.
pub async fn remux(client: &Client, input: &Path, out: &Path) -> Result<()> {
    if client.ffmpeg().is_none() {
        client.warn("ffmpeg not found; keeping MPEG-TS data as-is");
        tokio::fs::rename(input, out).await?;
        return Ok(());
    }
    let tmp = with_suffix(out, "temp").with_extension(out.extension().unwrap_or_default());
    let mut args: Vec<std::ffi::OsString> = vec!["-i".into(), input.into(), "-map".into(), "0".into(), "-c".into(), "copy".into()];
    if faststart(out) {
        args.extend(["-f".into(), "mp4".into(), "-movflags".into(), "+faststart".into()]);
    }
    args.push(tmp.clone().into());
    let refs: Vec<&std::ffi::OsStr> = args.iter().map(|a| a.as_os_str()).collect();
    run_ffmpeg(client, &refs).await?;
    tokio::fs::rename(&tmp, out).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn work_splitting() {
        use super::{Work, gaps};
        assert_eq!(gaps(&[], 100), vec![(0, 99)]);
        assert_eq!(gaps(&[(0, 9), (50, 59)], 100), vec![(10, 49), (60, 99)]);
        assert_eq!(gaps(&[(0, 99)], 100), vec![]);
        let w = Work::new(vec![(0, 99)], vec![], 10);
        let a = w.next().unwrap();
        let b = w.next().unwrap(); // steals the second half of a
        assert_eq!(*a.st.lock().unwrap(), (0, 49));
        assert_eq!(*b.st.lock().unwrap(), (50, 99));
        let c = w.next().unwrap(); // splits a largest segment again
        assert_eq!(*c.st.lock().unwrap(), (25, 49));
        assert_eq!(*a.st.lock().unwrap(), (0, 24));
        a.st.lock().unwrap().0 = 25; // a finished
        b.st.lock().unwrap().0 = 95; // 5 bytes left: too small to split
        c.st.lock().unwrap().0 = 45;
        assert!(w.next().is_none());
        assert_eq!(w.mark(0, 24), vec![(0, 24)]);
        assert_eq!(w.mark(25, 44), vec![(0, 44)]);
        assert_eq!(w.mark(50, 94), vec![(0, 44), (50, 94)]);
    }

    #[test]
    fn content_range() {
        assert_eq!(super::parse_content_range_total("bytes 0-99/12345"), Some(12345));
        assert_eq!(super::parse_content_range_total("bytes 0-99/*"), None);
    }
}
