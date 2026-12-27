//! Terminal output for the CLI: headers, live progress (one line per active
//! download when several run at once), summaries.
//!
//! Everything written to stderr goes through [`Ui::emit`], which erases the
//! live area, prints permanent lines above it and redraws it, so parallel
//! downloads never garble each other.

use rdlp::download::{Downloaded, Event};
use rdlp::utils::format_bytes;
use rdlp::{Format, Info, Progress};
use std::io::{IsTerminal, Write};
use std::sync::Mutex;
use std::time::Duration;

const SPIN: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub struct Ui {
    quiet: bool,
    tty: bool,
    color: bool,
    width: usize,
    tz_offset: i64,
    /// several downloads at once: one compact line each
    compact: bool,
    jobs: usize,
    live: Mutex<Live>,
}

#[derive(Default)]
struct Live {
    slots: Vec<Slot>,
    drawn: usize,
    frame: usize,
    next_id: usize,
    jobs_done: usize,
}

struct Slot {
    id: usize,
    title: String,
    status: Option<String>,
    progress: Option<Progress>,
}

/// A piece of a line with its style (ANSI SGR code, "" = plain).
type Seg = (&'static str, String);

impl Ui {
    pub fn new(quiet: bool, compact: bool, jobs: usize) -> Self {
        let tty = std::io::stderr().is_terminal();
        let color = tty && std::env::var_os("NO_COLOR").is_none() && std::env::var("TERM").map_or(true, |t| t != "dumb");
        Self {
            quiet,
            tty,
            color,
            width: if tty { term_width() } else { 100 },
            tz_offset: local_tz_offset(),
            compact,
            jobs,
            live: Mutex::new(Live::default()),
        }
    }

    fn paint(&self, code: &str, s: &str) -> String {
        if self.color && !code.is_empty() { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_string() }
    }
    fn bold(&self, s: &str) -> String {
        self.paint("1", s)
    }
    fn dim(&self, s: &str) -> String {
        self.paint("2", s)
    }
    fn green(&self, s: &str) -> String {
        self.paint("32", s)
    }
    fn cyan(&self, s: &str) -> String {
        self.paint("36", s)
    }
    fn yellow(&self, s: &str) -> String {
        self.paint("33", s)
    }
    fn red(&self, s: &str) -> String {
        self.paint("31", s)
    }
    fn render(&self, segs: &[Seg]) -> String {
        segs.iter().map(|(c, s)| self.paint(c, s)).collect()
    }

    /// Update the live state and/or print permanent `lines`, then redraw.
    fn emit(&self, lines: &[String], update: impl FnOnce(&mut Live)) {
        let mut live = self.live.lock().unwrap();
        update(&mut live);
        if self.quiet {
            return;
        }
        let mut out = String::new();
        if self.tty
            && live.drawn > 0 {
                out.push_str("\r\x1b[K");
                for _ in 1..live.drawn {
                    out.push_str("\x1b[1A\r\x1b[K");
                }
            }
        for l in lines {
            out.push_str(l);
            out.push('\n');
        }
        if self.tty {
            live.frame = (live.frame + 1) % SPIN.len();
            let rows = self.live_lines(&live);
            live.drawn = rows.len();
            out.push_str(&rows.join("\n"));
        }
        let mut e = std::io::stderr().lock();
        let _ = e.write_all(out.as_bytes());
        let _ = e.flush();
    }

    fn live_lines(&self, live: &Live) -> Vec<String> {
        let mut rows: Vec<String> = live.slots.iter().map(|s| self.slot_line(s, live.frame)).collect();
        if self.compact && !live.slots.is_empty() {
            let speed: f64 = live.slots.iter().filter_map(|s| s.progress.as_ref()).map(|p| p.speed).sum();
            let mut t = format!("{}/{} finished · {} active", live.jobs_done, self.jobs, live.slots.len());
            if speed > 0.0 {
                t.push_str(&format!(" · {}/s total", format_bytes(speed)));
            }
            rows.push(self.render(&[("36", "  ━━ ".into()), ("2", t)]));
        }
        rows
    }

    fn slot_line(&self, s: &Slot, frame: usize) -> String {
        let max = self.width.saturating_sub(1);
        let spin: Seg = ("36", SPIN[frame].into());
        // a status (fetching, merging, …) wins over a stale progress snapshot
        let p = if s.status.is_some() { None } else { s.progress.as_ref() };
        let Some(p) = p else {
            let status = s.status.clone().unwrap_or_else(|| "starting…".into());
            let mut segs: Vec<Seg> = vec![("", "  ".into()), spin, ("", " ".into())];
            {
                let room = max.saturating_sub(dwidth(&status) + 6);
                segs.push(("1", truncate(&s.title, room)));
                segs.push(("", "  ".into()));
            }
            segs.push(("2", status));
            return self.render(&segs);
        };
        let size = match p.total {
            Some(t) => format!("{} / {}", format_bytes(p.downloaded as f64), format_bytes(t as f64)),
            None => format_bytes(p.downloaded as f64),
        };
        let speed = format!("{}/s", format_bytes(p.speed));
        let eta = match p.eta {
            Some(e) if p.speed > 0.0 && self.compact => format!("ETA {}", clock(e)),
            Some(e) if p.speed > 0.0 => format!("ETA {} · done at {}", clock(e), self.clock_at(e)),
            _ => "ETA --:--".into(),
        };
        let frac = p.total.filter(|t| *t > 0).map(|t| (p.downloaded as f64 / t as f64).clamp(0.0, 1.0));
        let pct = frac.map(|f| format!("{:>3.0}%", f * 100.0)).unwrap_or_else(|| "    ".into());
        let tail = format!("{size}  {speed}  {eta}");
        if self.compact && frac.is_none() {
            // size unknown yet (HLS start): spinner, title, bytes so far
            let info = if p.downloaded == 0 { "starting…".to_string() } else { format!("{size}  {speed}") };
            let room = max.saturating_sub(dwidth(&info) + 6);
            return self.render(&[("", "  ".into()), spin, ("", " ".into()), ("1", truncate(&s.title, room)), ("", "  ".into()), ("2", info)]);
        }
        if self.compact {
            let bar_w = 14;
            let used = 2 + bar_w + 1 + 4 + 2 + 2 + dwidth(&tail);
            let title = truncate(&s.title, max.saturating_sub(used).max(8));
            let pad = " ".repeat(max.saturating_sub(used).max(8).saturating_sub(dwidth(&title)));
            let mut segs: Vec<Seg> = vec![("", "  ".into())];
            segs.extend(self.bar(frac, bar_w, &spin));
            segs.extend([("", " ".into()), ("1", pct), ("", "  ".into()), ("", title + &pad), ("", "  ".into())]);
            segs.extend([("2", size), ("", "  ".into()), ("32", speed), ("", "  ".into()), ("2", eta)]);
            return self.render(&segs);
        }
        let bar_w = max.saturating_sub(dwidth(&tail) + 10).clamp(10, 40);
        let mut segs: Vec<Seg> = vec![("", "  ".into())];
        segs.extend(self.bar(frac, bar_w, &spin));
        segs.extend([("", " ".into()), ("1", pct), ("", " ".into()), ("", size), ("", "  ".into()), ("32", speed), ("", "  ".into()), ("2", eta)]);
        self.render(&segs)
    }

    fn bar(&self, frac: Option<f64>, width: usize, spin: &Seg) -> Vec<Seg> {
        let Some(frac) = frac else { return vec![spin.clone(), ("", " ".repeat(width.saturating_sub(1)))] };
        let filled = frac * width as f64;
        let full = filled.floor() as usize;
        let head = if full < width && filled - full as f64 >= 0.5 { "╸" } else { "" };
        let rest = width - full - head.chars().count();
        vec![("32", format!("{}{head}", "━".repeat(full))), ("2", "━".repeat(rest))]
    }

    // ---------------------------------------------------------------- jobs

    /// Register a URL being processed; returns its slot id.
    pub fn start(&self, url: &str) -> usize {
        let mut id = 0;
        let title = rdlp::client::clean_url(url);
        let title = title.split_once("://").map_or(title.as_str(), |(_, r)| r).trim_start_matches("www.").to_string();
        self.emit(&[], |l| {
            id = l.next_id;
            l.next_id += 1;
            l.slots.push(Slot { id, title, status: Some("fetching info…".into()), progress: None });
        });
        id
    }

    fn slot(l: &mut Live, id: usize) -> Option<&mut Slot> {
        l.slots.iter_mut().find(|s| s.id == id)
    }

    pub fn header(&self, id: usize, info: &Info, sel: &[Format]) {
        let mut lines = Vec::new();
        if !self.compact {
            lines.push(String::new());
            lines.push(format!("{} {}", self.cyan("▶"), self.bold(&truncate(&info.title, self.width.saturating_sub(3)))));
            let mut meta: Vec<String> = vec![site_name(info.extractor_key.as_deref().unwrap_or("?")).to_string()];
            if let Some(u) = info.uploader.as_ref().or(info.channel.as_ref()) {
                meta.push(u.clone());
            }
            if let Some(d) = info.duration {
                meta.push(clock(d));
            }
            meta.push(info.id.clone());
            lines.push(format!("  {}", self.dim(&meta.join(" · "))));
            let size = estimate_size(sel, info.duration).map(|n| format!("~{}", format_bytes(n as f64)));
            let mut l = vec![describe(sel), format!("format {}", sel.iter().map(|f| f.format_id.as_str()).collect::<Vec<_>>().join("+"))];
            l.extend(size);
            lines.push(format!("  {}", self.dim(&l.join(" · "))));
        }
        let title = info.title.clone();
        self.emit(&lines, |l| match Self::slot(l, id) {
            Some(s) => {
                s.title = title;
                s.status = None;
                s.progress = None;
            }
            None => l.slots.push(Slot { id, title, status: None, progress: None }),
        });
    }

    pub fn progress(&self, id: usize, p: &Progress) {
        if p.finished || !self.tty {
            return;
        }
        let p = p.clone();
        self.emit(&[], |l| {
            if let Some(s) = Self::slot(l, id) {
                s.status = None;
                s.progress = Some(p);
            }
        });
    }

    pub fn event(&self, id: usize, e: &Event) {
        let status = match e {
            Event::Merging(_) => "merging video + audio (no re-encode)…".to_string(),
            Event::Remuxing(_) => "converting to the final container…".to_string(),
            Event::Waiting { secs, .. } => format!("waiting {secs}s for YouTube to release the stream…"),
            Event::Resuming { bytes } => {
                let line = format!("  {} Resuming: {} already downloaded", self.yellow("↻"), format_bytes(*bytes as f64));
                self.emit(if self.compact { &[] } else { std::slice::from_ref(&line) }, |_| {});
                return;
            }
            Event::AlreadyDownloaded(_) => return,
        };
        self.emit(&[], |l| {
            if let Some(s) = Self::slot(l, id) {
                s.status = Some(status);
                s.progress = None;
            }
        });
    }

    fn remove(l: &mut Live, id: usize) {
        l.slots.retain(|s| s.id != id);
    }

    /// A URL has been fully processed.
    pub fn job_done(&self, id: usize) {
        self.emit(&[], |l| {
            Self::remove(l, id);
            l.jobs_done += 1;
        });
    }

    pub fn summary(&self, id: usize, d: &Downloaded, extract: Duration) {
        let name = d.path.display().to_string();
        let avg = d.downloaded_bytes as f64 / d.download_time.as_secs_f64().max(0.001);
        let total = extract + d.download_time + d.postprocess_time;
        let lines = if self.compact {
            let file = d.path.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or(name);
            let detail = if d.already_downloaded {
                format!("{} · already downloaded", format_bytes(d.file_size as f64))
            } else {
                format!("{} · {} · {} · {}/s", format_bytes(d.file_size as f64), describe(&d.formats), secs(total), format_bytes(avg))
            };
            let room = self.width.saturating_sub(dwidth(&detail) + 6).max(16);
            vec![format!("{} {}  {}", self.green("✔"), truncate(&file, room), self.dim(&detail))]
        } else if d.already_downloaded {
            vec![
                format!("{} {} {}", self.green("✔"), self.bold("Already downloaded"), name),
                format!("  {}", self.dim(&format!("{} · nothing to do", format_bytes(d.file_size as f64)))),
            ]
        } else {
            let ext = d.path.extension().and_then(|e| e.to_str()).unwrap_or("");
            let label = |s: &str| self.dim(&format!("{s:<6}"));
            let mut t = format!("fetch info {} · download {}", secs(extract), secs(d.download_time));
            if d.formats.len() > 1 {
                t.push_str(&format!(" · merge {}", secs(d.postprocess_time)));
            } else if d.postprocess_time >= Duration::from_millis(100) {
                t.push_str(&format!(" · convert {}", secs(d.postprocess_time)));
            }
            let mut v = vec![
                format!("{} {} {}", self.green("✔"), self.bold("Done in"), self.bold(&secs(total))),
                format!("  {} {}", label("File"), name),
                format!("  {} {} · {} · {}", label("Size"), self.bold(&format_bytes(d.file_size as f64)), describe(&d.formats), ext),
                format!("  {} {t}", label("Time")),
                format!("  {} avg {}/s · peak {}/s", label("Speed"), self.green(&format_bytes(avg)), format_bytes(d.peak_speed.max(avg))),
            ];
            if d.resumed_bytes > 0 {
                v.push(format!("  {} {} reused from the interrupted download", label("Resume"), format_bytes(d.resumed_bytes as f64)));
            }
            v
        };
        self.emit(&lines, |l| Self::remove(l, id));
    }

    /// `what` names the failed item in compact mode (title or URL).
    pub fn error(&self, id: Option<usize>, what: &str, err: &rdlp::Error, verbose: bool) {
        let msg = if verbose { err.detail() } else { err.to_string() };
        let mut lines = vec![if self.compact {
            format!("{} {}: {}", self.red("✖"), truncate(what, 50), msg)
        } else {
            format!("{} {}", self.red("✖ ERROR:"), msg)
        }];
        if let Some(h) = err.hint() {
            lines.push(format!("  {} {}", self.yellow("💡"), h));
        }
        // errors are shown even with --quiet
        if self.quiet {
            eprintln!("{}", lines.join("\n"));
            return;
        }
        self.emit(&lines, |l| {
            if let Some(id) = id {
                Self::remove(l, id);
            }
        });
    }

    pub fn batch_summary(&self, ok: usize, skipped: usize, failed: usize, bytes: u64, elapsed: Duration) {
        if ok + skipped + failed < 2 {
            return;
        }
        let mut parts = vec![format!("{ok} downloaded")];
        if skipped > 0 {
            parts.push(format!("{skipped} already there"));
        }
        if failed > 0 {
            parts.push(self.red(&format!("{failed} failed")));
        }
        parts.push(format!("{} in {}", format_bytes(bytes as f64), secs(elapsed)));
        if bytes > 0 && elapsed.as_secs_f64() > 0.0 {
            parts.push(format!("{}/s overall", format_bytes(bytes as f64 / elapsed.as_secs_f64())));
        }
        self.emit(&[String::new(), format!("{} {}", self.cyan("━━ Summary:"), parts.join(" · "))], |_| {});
    }

    /// Local wall-clock time `secs_from_now` seconds from now, `HH:MM:SS`.
    fn clock_at(&self, secs_from_now: f64) -> String {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        let t = (now + secs_from_now.round() as i64 + self.tz_offset).rem_euclid(86_400);
        format!("{:02}:{:02}:{:02}", t / 3600, t % 3600 / 60, t % 60)
    }
}

/// Terminal column width of `s` (CJK and emoji take two columns).
fn dwidth(s: &str) -> usize {
    s.chars().map(cwidth).sum()
}

fn cwidth(c: char) -> usize {
    let u = c as u32;
    match u {
        0x0300..=0x036F | 0x200B..=0x200F | 0xFE00..=0xFE0F => 0,
        0x1100..=0x115F | 0x2E80..=0x303E | 0x3041..=0x33FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xA000..=0xA4CF | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF | 0xFE30..=0xFE4F | 0xFF00..=0xFF60 | 0xFFE0..=0xFFE6 | 0x1F300..=0x1F64F | 0x1F900..=0x1F9FF | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

fn site_name(key: &str) -> &str {
    match key {
        "Youtube" => "YouTube",
        "InstagramUser" => "Instagram",
        "Twitter" => "X",
        "XiaoHongShu" => "Xiaohongshu",
        k => k,
    }
}

/// e.g. `3840x2160 av01 + opus`
fn describe(sel: &[Format]) -> String {
    let video = sel.iter().find(|f| f.has_video());
    let audio = sel.iter().find(|f| f.has_audio());
    let mut s = String::new();
    if let Some(v) = video {
        s.push_str(&v.resolution());
        if let Some(c) = v.vcodec.as_deref().filter(|c| *c != "none") {
            s.push(' ');
            s.push_str(c.split('.').next().unwrap_or(c));
        }
    }
    if let Some(a) = audio.and_then(|a| a.acodec.as_deref()).filter(|c| *c != "none") {
        if !s.is_empty() {
            s.push_str(" + ");
        }
        s.push_str(a.split('.').next().unwrap_or(a));
    }
    if s.is_empty() { "unknown format".into() } else { s }
}

fn estimate_size(sel: &[Format], duration: Option<f64>) -> Option<u64> {
    let mut sum = 0u64;
    for f in sel {
        sum += f.filesize.or(f.filesize_approx).or_else(|| Some((f.tbr? * 125.0 * duration?) as u64))?;
    }
    (sum > 0).then_some(sum)
}

/// `3:33`, `1:02:03`
fn clock(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// `0.8s`, `19.2s`, `2m 05s`
fn secs(d: Duration) -> String {
    let s = d.as_secs_f64();
    if s < 60.0 { format!("{s:.1}s") } else { format!("{}m {:02}s", s as u64 / 60, s as u64 % 60) }
}

/// Cut `s` to at most `n` terminal columns, ending with `…` when cut.
fn truncate(s: &str, n: usize) -> String {
    if dwidth(s) <= n || n < 2 {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = cwidth(c);
        if w + cw > n - 1 {
            break;
        }
        out.push(c);
        w += cw;
    }
    out + "…"
}

fn term_width() -> usize {
    std::fs::File::open("/dev/tty")
        .ok()
        .and_then(|tty| std::process::Command::new("stty").arg("size").stdin(tty).output().ok())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.split_whitespace().nth(1)?.parse().ok())
        .unwrap_or(100)
}

/// Seconds east of UTC (from `date +%z`), 0 if unknown.
fn local_tz_offset() -> i64 {
    let out = std::process::Command::new("date").arg("+%z").output().ok();
    let s = out.and_then(|o| String::from_utf8(o.stdout).ok()).unwrap_or_default();
    let s = s.trim();
    if s.len() != 5 {
        return 0;
    }
    let sign = if s.starts_with('-') { -1 } else { 1 };
    let h: i64 = s[1..3].parse().unwrap_or(0);
    let m: i64 = s[3..5].parse().unwrap_or(0);
    sign * (h * 3600 + m * 60)
}
