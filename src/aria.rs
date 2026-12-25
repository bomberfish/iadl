//! Running aria2c: either as a quiet RPC-driven backend with our own progress
//! display, or handed the terminal outright (--progress aria2).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use console::style;
use indicatif::{HumanBytes, MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

use crate::cli::Cli;
use crate::plan::{Job, Kind, input_file};
use crate::ui::BRAILLE;

/// Options for the aria2c process as a whole.
pub fn global_opts(cli: &Cli) -> Vec<String> {
    let mut v = vec![
        format!("--max-concurrent-downloads={}", cli.jobs),
        format!("--max-connection-per-server={}", cli.connections),
        format!("--split={}", cli.connections),
        format!("--min-split-size={}", cli.split_size),
        format!("--max-tries={}", cli.max_tries),
        "--retry-wait=5".into(),
        "--connect-timeout=30".into(),
        "--timeout=60".into(),
        "--file-allocation=none".into(),
        "--continue=true".into(),
        "--auto-file-renaming=false".into(),
        // --overwrite deletes files up front instead; letting aria2 overwrite would
        // also throw away the prefix kept from the speed test
        "--allow-overwrite=false".into(),
        "--uri-selector=adaptive".into(),
        "--remote-time=true".into(),
        "--disk-cache=64M".into(),
        "--summary-interval=0".into(),
        "--console-log-level=warn".into(),
        "--follow-torrent=true".into(),
        "--bt-save-metadata=false".into(),
        // otherwise every torrent sent over RPC is saved as <infohash>.torrent in the cwd
        "--rpc-save-upload-metadata=false".into(),
        format!("--user-agent={}", crate::USER_AGENT),
    ];
    match cli.seed_ratio {
        Some(r) => v.push(format!("--seed-ratio={r}")),
        None => v.push("--seed-time=0".into()),
    }
    v.extend(cli.aria2_opts.iter().cloned());
    v.extend(cli.aria2_args.iter().cloned());
    v
}

// ------------------------------------------------------------------ exec mode

/// Hand everything to a foreground aria2c with its own console readout.
pub async fn run_exec(bin: &PathBuf, global: &[String], jobs: &[Job]) -> Result<i32> {
    let tmp = std::env::temp_dir().join(format!("ia-{}", std::process::id()));
    std::fs::create_dir_all(&tmp)?;
    let mut torrents = HashMap::new();
    for (i, job) in jobs.iter().enumerate() {
        if let Kind::Torrent { bytes, .. } = &job.kind {
            let p = tmp.join(format!("job{i}.torrent"));
            std::fs::write(&p, bytes)?;
            torrents.insert(i, p.to_string_lossy().into_owned());
        }
    }
    let list = tmp.join("input.txt");
    std::fs::write(&list, input_file(jobs, |i| torrents.get(&i).cloned()))?;

    let mut child = Command::new(bin)
        .args(global)
        .arg(format!("--input-file={}", list.display()))
        .stdin(Stdio::inherit())
        .spawn()
        .with_context(|| format!("couldn't run {}", bin.display()))?;
    // aria2c shares our process group and gets ^C itself; just outlive it
    let status = loop {
        tokio::select! {
            s = child.wait() => break s?,
            _ = tokio::signal::ctrl_c() => {}
        }
    };
    let _ = std::fs::remove_dir_all(&tmp);
    if status.success() {
        for job in jobs {
            if let Kind::Torrent { cleanup, .. } = &job.kind {
                remove_placeholders(cleanup);
            }
        }
    }
    Ok(status.code().unwrap_or(130))
}

// ------------------------------------------------------------------- rpc mode

#[derive(Copy, Clone, PartialEq, Eq)]
pub enum Display {
    Bars,
    Plain,
    Json,
    None,
}

#[derive(Default)]
pub struct Outcome {
    pub done: usize,
    pub failed: usize,
    /// Files in the run, finished or not.
    pub files: usize,
    /// Bytes transferred by this run only (not what a resumed file already had).
    pub bytes: u64,
    /// Bytes that were already on disk from earlier runs when this one started.
    pub resumed: u64,
    pub elapsed: Duration,
    pub interrupted: bool,
}

struct Rpc {
    http: reqwest::Client,
    url: String,
    token: String,
}

impl Rpc {
    async fn call(&self, method: &str, mut params: Vec<Value>) -> Result<Value> {
        params.insert(0, json!(format!("token:{}", self.token)));
        let body = json!({ "jsonrpc": "2.0", "id": "ia", "method": method, "params": params });
        let r: Value = self
            .http
            .post(&self.url)
            .json(&body)
            .send()
            .await?
            .json()
            .await?;
        if let Some(e) = r.get("error") {
            bail!("{}", e["message"].as_str().unwrap_or("aria2 rpc error"));
        }
        Ok(r["result"].clone())
    }

    /// Several calls in one round trip; each result is Ok(value) or Err(message).
    async fn multicall(
        &self,
        calls: Vec<(&str, Vec<Value>)>,
    ) -> Result<Vec<Result<Value, String>>> {
        let tok = json!(format!("token:{}", self.token));
        let list: Vec<Value> = calls
            .into_iter()
            .map(|(m, mut p)| {
                p.insert(0, tok.clone());
                json!({ "methodName": m, "params": p })
            })
            .collect();
        let body =
            json!({ "jsonrpc": "2.0", "id": "ia", "method": "system.multicall", "params": [list] });
        let r: Value = self
            .http
            .post(&self.url)
            .json(&body)
            .send()
            .await?
            .json()
            .await?;
        if let Some(e) = r.get("error") {
            bail!("{}", e["message"].as_str().unwrap_or("aria2 rpc error"));
        }
        Ok(r["result"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|v| match v {
                Value::Array(mut a) if !a.is_empty() => Ok(a.swap_remove(0)),
                other => Err(other["message"].as_str().unwrap_or("rpc fault").to_string()),
            })
            .collect())
    }
}

struct Backend {
    child: Child,
    rpc: Rpc,
    stderr: Arc<Mutex<String>>,
}

impl Backend {
    async fn start(bin: &PathBuf, global: &[String]) -> Result<Self> {
        let port = std::net::TcpListener::bind("127.0.0.1:0")?
            .local_addr()?
            .port();
        let token = format!("{:032x}", rand::random::<u128>());
        let mut cmd = Command::new(bin);
        cmd.args(global)
            .args([
                "--enable-rpc=true",
                "--rpc-listen-all=false",
                "--rpc-max-request-size=256M",
                "--quiet=true",
                "--enable-color=false",
            ])
            .arg(format!("--rpc-listen-port={port}"))
            .arg(format!("--rpc-secret={token}"))
            .arg(format!("--stop-with-process={}", std::process::id()))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // own process group: ^C comes to us, and we shut aria2 down cleanly
        #[cfg(unix)]
        cmd.process_group(0);
        #[cfg(windows)]
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP);
        let mut child = cmd
            .spawn()
            .with_context(|| format!("couldn't run {}", bin.display()))?;

        let stderr = Arc::new(Mutex::new(String::new()));
        if let Some(mut pipe) = child.stderr.take() {
            let buf = stderr.clone();
            tokio::spawn(async move {
                let mut s = String::new();
                let _ = pipe.read_to_string(&mut s).await;
                buf.lock().unwrap().push_str(&s);
            });
        }

        let rpc = Rpc {
            http: reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(30))
                .build()?,
            url: format!("http://127.0.0.1:{port}/jsonrpc"),
            token,
        };
        let mut b = Backend { child, rpc, stderr };
        for _ in 0..100 {
            if let Some(st) = b.child.try_wait()? {
                tokio::time::sleep(Duration::from_millis(50)).await;
                bail!("aria2c exited ({st}) during startup:\n{}", b.stderr_text());
            }
            if b.rpc.call("aria2.getVersion", vec![]).await.is_ok() {
                return Ok(b);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        bail!("aria2c RPC didn't come up")
    }

    fn stderr_text(&self) -> String {
        self.stderr.lock().unwrap().trim().to_string()
    }

    async fn add(&self, job: &Job) -> Result<String> {
        let opts = Value::Object(job.rpc_options());
        let gid = match &job.kind {
            Kind::Http { uris } => {
                self.rpc
                    .call("aria2.addUri", vec![json!(uris), opts])
                    .await?
            }
            Kind::Torrent { bytes, .. } => {
                let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
                self.rpc
                    .call("aria2.addTorrent", vec![json!(b64), json!([]), opts])
                    .await?
            }
        };
        gid.as_str()
            .map(String::from)
            .ok_or_else(|| anyhow!("aria2 returned no gid"))
    }

    /// After an interrupt, let aria2 write control files so the next run
    /// resumes. Otherwise every download has already stopped and its state is
    /// on disk, so skip aria2's fixed ~4s shutdown delay and just kill it.
    async fn stop(mut self, graceful: bool) {
        if !graceful {
            let _ = self.child.kill().await;
            return;
        }
        let _ = self.rpc.call("aria2.shutdown", vec![]).await;
        if tokio::time::timeout(Duration::from_secs(20), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.rpc.call("aria2.forceShutdown", vec![]).await;
            if tokio::time::timeout(Duration::from_secs(10), self.child.wait())
                .await
                .is_err()
            {
                let _ = self.child.kill().await;
            }
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum St {
    Pending,
    Active,
    Complete,
    Failed,
}

struct Track {
    label: String,
    /// Where an HTTP download lands (dir/out), for skipping its md5 check.
    path: Option<PathBuf>,
    /// Fully downloaded and aria2 is reading it back to check the md5.
    verifying: bool,
    gid: Option<String>,
    total: u64,
    done: u64,
    /// Bytes that were already on disk from earlier runs (see `observe`).
    resumed: u64,
    last_done: u64,
    last_speed: u64,
    last_at: Option<Instant>,
    speed: u64,
    /// Smoothed speed for the ETA, so it doesn't jump with every sample.
    rate: Ewma,
    state: St,
    bar: Option<ProgressBar>,
    started: Option<Instant>,
    torrent: bool,
    files: usize,
}

impl Track {
    /// What this run transferred for the file.
    fn session(&self) -> u64 {
        self.done.saturating_sub(self.resumed)
    }

    /// Separate what this run downloads from what a resumed file already had.
    /// aria2 reports a resumed download as 0 bytes at first, then jumps to the
    /// saved progress once it has loaded its control file, so no single
    /// reading is a reliable baseline. Instead, growth between polls that's far
    /// beyond what the measured speed allows is counted as already done.
    fn observe(&mut self) {
        const SLACK: u64 = 16 << 20;
        let now = Instant::now();
        let dt = self
            .last_at
            .map(|t| now - t)
            .unwrap_or(Duration::ZERO)
            .as_secs_f64();
        if self.done < self.last_done {
            // restarted from scratch (e.g. after a checksum failure)
            self.resumed = self.resumed.min(self.done);
        } else {
            let grew = self.done - self.last_done;
            let rate = self.speed.max(self.last_speed) as f64;
            let plausible = (rate * dt * 2.0) as u64 + SLACK;
            if grew > plausible {
                self.resumed += grew - (rate * dt) as u64;
            }
        }
        self.last_done = self.done;
        self.last_speed = self.speed;
        self.last_at = Some(now);
    }
}

const KEYS: &[&str] = &[
    "status",
    "totalLength",
    "completedLength",
    "downloadSpeed",
    "connections",
    "numSeeders",
    "seeder",
    "errorCode",
    "errorMessage",
    "verifiedLength",
    "verifyIntegrityPending",
];

pub async fn run_rpc(
    bin: &PathBuf,
    global: &[String],
    jobs: &[Job],
    display: Display,
    summary_every: Option<Duration>,
) -> Result<Outcome> {
    let backend = Backend::start(bin, global).await?;
    let t0 = Instant::now();
    let mut out = Outcome::default();

    let mp = MultiProgress::with_draw_target(match display {
        Display::Bars => ProgressDrawTarget::stderr_with_hz(8),
        _ => ProgressDrawTarget::hidden(),
    });
    let mut layout = Layout::detect();
    let total_bar = mp.add(ProgressBar::new(0));
    total_bar.set_style(layout.total_style());
    if display == Display::Bars {
        total_bar.enable_steady_tick(Duration::from_millis(80));
    }

    let mut tracks: Vec<Track> = Vec::with_capacity(jobs.len());
    for job in jobs {
        let mut t = Track {
            label: job.label.clone(),
            path: match &job.kind {
                Kind::Http { .. } => {
                    let get = |k: &str| job.opts.iter().find(|(o, _)| o == k).map(|(_, v)| v);
                    get("out").map(|out| Path::new(get("dir").map_or(".", |d| d)).join(out))
                }
                _ => None,
            },
            verifying: false,
            gid: None,
            total: job.size.unwrap_or(0),
            done: 0,
            resumed: 0,
            last_done: 0,
            last_speed: 0,
            last_at: None,
            speed: 0,
            rate: Ewma::default(),
            state: St::Pending,
            bar: None,
            started: None,
            torrent: job.is_torrent(),
            files: match &job.kind {
                Kind::Torrent { files, .. } => *files,
                _ => 1,
            },
        };
        match backend.add(job).await {
            Ok(gid) => t.gid = Some(gid),
            Err(e) => {
                t.state = St::Failed;
                out.failed += t.files;
                report_fail(display, &mp, &t.label, None, &e.to_string());
            }
        }
        tracks.push(t);
    }

    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let mut last_report = Instant::now();
    let mut last_ok = Instant::now();
    let mut last_stall = Instant::now();
    let mut last_json = Instant::now();
    let mut total_rate = Ewma::default();
    let mut backend = backend;
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);

    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = &mut ctrl_c => {
                out.interrupted = true;
                break;
            }
            st = backend.child.wait() => {
                let st = st?;
                total_bar.finish_and_clear();
                bail!("aria2c exited unexpectedly ({st}){}", match backend.stderr_text() {
                    s if s.is_empty() => String::new(),
                    s => format!(":\n{s}"),
                });
            }
        }

        let live: Vec<usize> = (0..tracks.len())
            .filter(|&i| matches!(tracks[i].state, St::Pending | St::Active))
            .collect();
        if live.is_empty() {
            break;
        }
        let calls = live
            .iter()
            .map(|&i| {
                (
                    "aria2.tellStatus",
                    vec![json!(tracks[i].gid.as_deref().unwrap()), json!(KEYS)],
                )
            })
            .collect();
        // aria2 answers RPC from the same loop that does its disk reads, so a
        // slow or contended disk (mostly while hashing existing data) can stall
        // it. Don't wait long: keep the display and Ctrl-C responsive, and say
        // why the numbers aren't moving.
        let polled =
            tokio::time::timeout(Duration::from_secs(2), backend.rpc.multicall(calls)).await;
        let results = match polled {
            Ok(Ok(r)) => {
                last_ok = Instant::now();
                r
            }
            _ => {
                // transient; the child-exit arm catches real deaths
                let quiet_for = last_ok.elapsed();
                if quiet_for >= Duration::from_secs(4) {
                    let note = format!("waiting on disk {}", clock(quiet_for));
                    match display {
                        Display::Bars => total_bar.set_message(style(note).yellow().to_string()),
                        Display::Plain if last_stall.elapsed() >= Duration::from_secs(30) => {
                            last_stall = Instant::now();
                            eprintln!("{}", style(note).yellow());
                        }
                        _ => {}
                    }
                }
                continue;
            }
        };

        for (&i, res) in live.iter().zip(results) {
            let t = &mut tracks[i];
            let s = match res {
                Ok(s) => s,
                Err(msg) => {
                    t.state = St::Failed;
                    out.failed += t.files;
                    finish_bar(&mp, t);
                    report_fail(display, &mp, &t.label, None, &msg);
                    continue;
                }
            };
            let num = |k: &str| {
                s[k].as_str()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0)
            };
            let total = num("totalLength");
            if total > 0 {
                t.total = total;
            }
            t.done = num("completedLength");
            t.speed = num("downloadSpeed");
            if matches!(s["status"].as_str(), Some("active" | "complete")) {
                t.observe();
            }
            t.verifying = t.total > 0
                && t.done >= t.total
                && (s.get("verifiedLength").is_some() || s.get("verifyIntegrityPending").is_some());
            t.rate.push(t.speed);
            match s["status"].as_str().unwrap_or("") {
                "active" => {
                    if t.state == St::Pending {
                        t.state = St::Active;
                        t.started = Some(Instant::now());
                        if display == Display::Bars {
                            let pb = mp.insert_before(&total_bar, ProgressBar::new(t.total));
                            pb.set_style(layout.file_style());
                            pb.set_prefix(layout.name(&t.label));
                            pb.enable_steady_tick(Duration::from_millis(80));
                            t.bar = Some(pb);
                        }
                        match display {
                            Display::Plain => eprintln!("{} {}", style("start").cyan(), t.label),
                            Display::Json => {
                                event(json!({"event": "start", "label": t.label, "total": t.total}))
                            }
                            _ => {}
                        }
                    }
                    if let Some(pb) = &t.bar {
                        pb.set_length(t.total);
                        pb.set_position(t.done);
                        let verifying = s.get("verifiedLength").is_some()
                            || s.get("verifyIntegrityPending").is_some();
                        let rate = layout.rate(t.speed, t.rate.eta(t.total.saturating_sub(t.done)));
                        let msg = if verifying {
                            let checked = num("verifiedLength");
                            let pct = (checked * 100).checked_div(t.total).unwrap_or(0);
                            if t.path.is_some() && t.done >= t.total {
                                format!("md5 check {pct:>3}%  ^C skips")
                            } else {
                                format!("checking existing {pct:>3}%")
                            }
                        } else if t.torrent && s["seeder"] == "true" {
                            format!("seeding, {} peers", num("connections"))
                        } else if t.torrent {
                            let peers =
                                format!("{}/{} seeds/conns", num("numSeeders"), num("connections"));
                            layout.extra(rate, peers, false)
                        } else {
                            layout.extra(rate, format!("{} conns", num("connections")), false)
                        };
                        pb.set_message(msg);
                    }
                }
                "complete" => {
                    if t.state == St::Pending {
                        t.started = Some(Instant::now());
                    }
                    t.state = St::Complete;
                    t.done = t.total;
                    if let Kind::Torrent { cleanup, .. } = &jobs[i].kind {
                        remove_placeholders(cleanup);
                    }
                    out.done += t.files;
                    finish_bar(&mp, t);
                    let secs = t.started.map(|s| s.elapsed().as_secs_f64()).unwrap_or(0.0);
                    let fresh = t.session();
                    // e.g. "286.56 MiB, 25.1 MiB/s" or, for a resumed file,
                    // "286.56 MiB, resumed: 68.56 MiB this run at 6.06 MiB/s"
                    let detail = if t.resumed == 0 {
                        format!("{}, {}", HumanBytes(t.total), avg(fresh, secs))
                    } else if fresh < 1 << 20 {
                        format!("{}, finished from an earlier run", HumanBytes(t.total))
                    } else {
                        format!(
                            "{}, resumed: {} this run at {}",
                            HumanBytes(t.total),
                            HumanBytes(fresh),
                            avg(fresh, secs)
                        )
                    };
                    match display {
                        Display::Bars | Display::Plain => {
                            let _ = mp_or_eprint(
                                &mp,
                                display,
                                format!(
                                    "{} {}  {}",
                                    style("done ").green(),
                                    t.label,
                                    style(detail).dim()
                                ),
                            );
                        }
                        Display::Json => event(
                            json!({"event": "done", "label": t.label, "bytes": t.total, "transferred": fresh, "secs": secs}),
                        ),
                        Display::None => {}
                    }
                }
                "error" | "removed" => {
                    t.state = St::Failed;
                    out.failed += t.files;
                    finish_bar(&mp, t);
                    let code = s["errorCode"].as_str().map(String::from);
                    let msg = s["errorMessage"].as_str().unwrap_or("removed").to_string();
                    report_fail(display, &mp, &t.label, code.as_deref(), &msg);
                }
                _ => {} // waiting, paused
            }
        }

        // aggregate
        let total: u64 = tracks.iter().map(|t| t.total).sum();
        let done: u64 = tracks.iter().map(|t| t.done).sum();
        let speed: u64 = tracks
            .iter()
            .filter(|t| t.state == St::Active)
            .map(|t| t.speed)
            .sum();
        let finished: usize = tracks
            .iter()
            .filter(|t| matches!(t.state, St::Complete | St::Failed))
            .map(|t| t.files)
            .sum();
        let nfiles: usize = tracks.iter().map(|t| t.files).sum();
        total_rate.push(speed);
        // queued files count too: this is when everything is done, not just what's running
        let eta = total_rate.eta(total.saturating_sub(done));
        // periodic snapshot that stays in the scrollback, like aria2c's own
        let report_due = summary_every.is_some_and(|every| last_report.elapsed() >= every);
        if report_due && matches!(display, Display::Bars | Display::Plain) {
            last_report = Instant::now();
            let lines = snapshot(
                &tracks,
                done,
                total,
                speed,
                eta,
                finished,
                nfiles,
                layout.width,
            );
            for l in lines {
                let _ = mp_or_eprint(&mp, display, l);
            }
        }
        match display {
            Display::Bars => {
                // follow terminal resizes
                let now = Layout::detect();
                if now.width != layout.width {
                    layout = now;
                    total_bar.set_style(layout.total_style());
                    for t in &tracks {
                        if let Some(pb) = &t.bar {
                            pb.set_style(layout.file_style());
                            pb.set_prefix(layout.name(&t.label));
                        }
                    }
                }
                total_bar.set_length(total);
                total_bar.set_position(done);
                total_bar.set_prefix(layout.name(&format!("total  {finished}/{nfiles} files")));
                let rate = layout.rate(speed, eta);
                let elapsed = format!("elapsed {}", clock(t0.elapsed()));
                total_bar.set_message(layout.extra(rate, elapsed, true));
            }
            Display::Json if last_json.elapsed() >= Duration::from_secs(1) => {
                last_json = Instant::now();
                event(
                    json!({"event": "progress", "completed": done, "total": total, "speed": speed,
                             "eta_secs": eta.map(|e| e.as_secs()), "files_done": finished, "files": nfiles,
                             "active": tracks.iter().filter(|t| t.state == St::Active).map(|t| json!({
                                 "label": t.label, "completed": t.done, "total": t.total, "speed": t.speed,
                                 "eta_secs": t.rate.eta(t.total.saturating_sub(t.done)).map(|e| e.as_secs()),
                             })).collect::<Vec<_>>()}),
                );
            }
            _ => {}
        }
    }

    for t in &mut tracks {
        finish_bar(&mp, t);
    }
    total_bar.finish_and_clear();
    if out.interrupted && display != Display::Json {
        eprintln!(
            "{}",
            style("interrupted, letting aria2 save its state (run again to resume)").yellow()
        );
    }
    backend.stop(out.interrupted).await;
    if out.interrupted {
        // Every byte of these is on disk; only the md5 check was cut short.
        // Without the control file the next run sees them as complete
        // instead of checking all over again.
        for t in tracks
            .iter_mut()
            .filter(|t| t.verifying && t.state == St::Active)
        {
            let Some(path) = &t.path else { continue };
            let ctl = PathBuf::from(format!("{}.aria2", path.display()));
            let size = std::fs::metadata(path).map(|m| m.len()).ok();
            if size == Some(t.total) && (!ctl.exists() || std::fs::remove_file(&ctl).is_ok()) {
                t.state = St::Complete;
                out.done += 1;
                if display != Display::Json {
                    eprintln!(
                        "{}  {}  {}",
                        style("done ").green(),
                        t.label,
                        style("downloaded, md5 check skipped").yellow()
                    );
                }
            }
        }
    }
    out.elapsed = t0.elapsed();
    out.files = tracks.iter().map(|t| t.files).sum();
    out.bytes = tracks.iter().map(Track::session).sum();
    out.resumed = tracks.iter().map(|t| t.resumed.min(t.done)).sum();
    Ok(out)
}

/// Files first, then the (new, deepest-first) directories; remove_dir only
/// succeeds on empty ones, so anything the user put there survives.
fn remove_placeholders(paths: &[PathBuf]) {
    for p in paths {
        if p.is_file() {
            let _ = std::fs::remove_file(p);
        } else if p.is_dir() {
            let _ = std::fs::remove_dir(p);
        }
    }
}

fn finish_bar(mp: &MultiProgress, t: &mut Track) {
    if let Some(pb) = t.bar.take() {
        pb.finish_and_clear();
        mp.remove(&pb);
    }
}

fn report_fail(display: Display, mp: &MultiProgress, label: &str, code: Option<&str>, msg: &str) {
    match display {
        Display::Json => {
            event(json!({"event": "error", "label": label, "code": code, "message": msg}))
        }
        _ => {
            let code = code
                .map(|c| format!(" [aria2 error {c}]"))
                .unwrap_or_default();
            let line = format!(
                "{} {label}  {}",
                style("fail ").red().bold(),
                style(format!("{msg}{code}")).red()
            );
            let _ = mp_or_eprint(mp, display, line);
        }
    }
}

fn mp_or_eprint(mp: &MultiProgress, display: Display, line: String) -> std::io::Result<()> {
    if display == Display::Bars {
        mp.println(line)
    } else {
        eprintln!("{line}");
        Ok(())
    }
}

fn event(v: Value) {
    println!("{v}");
}

pub fn avg(bytes: u64, secs: f64) -> String {
    if secs < 0.05 {
        "instant".into()
    } else {
        format!("{}/s", HumanBytes((bytes as f64 / secs) as u64))
    }
}

/// Column widths for the progress lines. Every column has a fixed width so
/// the bars line up, and the whole line stays narrower than the terminal: a
/// line that wraps throws off the redraw and leaves the display misaligned.
struct Layout {
    width: usize,
    /// Room for byte counts and connection details.
    wide: bool,
    name: usize,
    bar: usize,
}

/// Width of the column after the eta ("48 conns", "elapsed 1h02m03s").
const EXTRA: usize = 17;

impl Layout {
    fn detect() -> Self {
        let width = console::Term::stderr()
            .size_checked()
            .map(|(_, w)| w as usize)
            .unwrap_or(100);
        // indent+spinner (4), gaps (2), rate+eta (24); wide adds the byte
        // counts "123.45 GiB / 123.45 GiB" (24) and EXTRA (2+17), narrow a
        // percentage (5). One column spare: some terminals wrap on the last.
        let base = 4 + 2 + 24 + 1;
        let wide_fixed = base + 24 + 2 + EXTRA;
        let wide = width >= wide_fixed + 40;
        let spare = width.saturating_sub(if wide { wide_fixed } else { base + 5 });
        let name = (spare * 3 / 5).clamp(6, 48);
        let bar = spare.saturating_sub(name).clamp(4, 40);
        Self {
            width,
            wide,
            name,
            bar,
        }
    }

    fn file_style(&self) -> ProgressStyle {
        self.style("  {spinner:.cyan} {prefix} {bar:W.cyan/black.bright} ")
    }

    fn total_style(&self) -> ProgressStyle {
        self.style("{spinner:.green}   {prefix:.bold} {bar:W.green/black.bright} ")
    }

    fn style(&self, head: &str) -> ProgressStyle {
        let tail = if self.wide {
            "{bytes:>10} / {total_bytes:<10} {msg}"
        } else {
            "{percent:>3}% {msg}"
        };
        let head = head.replace(":W.", &format!(":{}.", self.bar));
        ProgressStyle::with_template(&format!("{head}{tail}"))
            .unwrap()
            .tick_strings(BRAILLE)
            .progress_chars("━╸━")
    }

    /// A label cut (keeping its end) and padded to the name column.
    fn name(&self, label: &str) -> String {
        format!("{:<w$}", shorten(label, self.name), w = self.name)
    }

    fn rate(&self, speed: u64, eta: Option<Duration>) -> String {
        format!(
            "{:>11}  eta {:>7}",
            format!("{}/s", HumanBytes(speed)),
            eta.map(clock).unwrap_or_else(|| "-".into())
        )
    }

    /// The trailing column, padded before styling so escapes don't count.
    fn extra(&self, rate: String, text: String, dim: bool) -> String {
        if !self.wide {
            return rate;
        }
        let text: String = format!("{text:<EXTRA$}").chars().take(EXTRA).collect();
        let text = if dim {
            style(text).dim().to_string()
        } else {
            text
        };
        format!("{rate}  {text}")
    }
}

/// The lines of a periodic progress report.
#[allow(clippy::too_many_arguments)]
fn snapshot(
    tracks: &[Track],
    done: u64,
    total: u64,
    speed: u64,
    eta: Option<Duration>,
    finished: usize,
    nfiles: usize,
    width: usize,
) -> Vec<String> {
    let pct = |d: u64, t: u64| {
        if t > 0 {
            d as f64 * 100.0 / t as f64
        } else {
            0.0
        }
    };
    let fmt_eta = |e: Option<Duration>| e.map(clock).unwrap_or_else(|| "-".into());
    let now = jiff::ZonedDateTime::now().strftime("%H:%M:%S").to_string();
    let mut v = vec![format!(
        "{} {:5.1}%  {} / {}  {}/s  eta {}  {finished}/{nfiles} files done",
        style(format!("[{now}]")).dim(),
        pct(done, total),
        HumanBytes(done),
        HumanBytes(total),
        HumanBytes(speed),
        fmt_eta(eta),
    )];
    let active: Vec<&Track> = tracks.iter().filter(|t| t.state == St::Active).collect();
    if active.len() > 1 {
        for t in active {
            v.push(
                style({
                    let head = format!(
                        "           {:5.1}%  {:>11}  eta {:>7}  ",
                        pct(t.done, t.total),
                        format!("{}/s", HumanBytes(t.speed)),
                        fmt_eta(t.rate.eta(t.total.saturating_sub(t.done))),
                    );
                    let room = width.saturating_sub(head.len() + 1).max(12);
                    format!("{head}{}", shorten(&t.label, room))
                })
                .dim()
                .to_string(),
            );
        }
    }
    v
}

/// Keep the end of long paths; that's usually where the interesting part is.
fn shorten(s: &str, width: usize) -> String {
    let n = s.chars().count();
    if n <= width {
        return s.to_string();
    }
    let tail: String = s.chars().skip(n - (width - 3)).collect();
    format!("...{tail}")
}

pub fn summary(out: &Outcome, skipped: usize) -> String {
    let plural = |n: usize| if n == 1 { "" } else { "s" };
    let rate = avg(out.bytes, out.elapsed.as_secs_f64());
    let mut s = if out.interrupted {
        format!(
            "{} after {}: {}/{} file{} finished, {} transferred ({rate})",
            style("stopped").yellow().bold(),
            clock(out.elapsed),
            out.done,
            out.files,
            plural(out.files),
            HumanBytes(out.bytes),
        )
    } else {
        format!(
            "{} {} file{}, {} transferred in {} ({rate})",
            style("fetched").bold(),
            out.done,
            plural(out.done),
            HumanBytes(out.bytes),
            clock(out.elapsed),
        )
    };
    if out.resumed > 0 {
        s += &format!(
            ", {} was already done from earlier runs",
            HumanBytes(out.resumed)
        );
    }
    if skipped > 0 {
        s += &format!(", {skipped} already present");
    }
    if out.failed > 0 {
        s += &format!(", {}", style(format!("{} failed", out.failed)).red().bold());
    }
    s
}

/// Exponentially weighted speed, sampled every poll (~250ms). Weighting
/// recent samples at 0.2 gives a time constant of about a second: steady
/// enough to read, quick enough to follow a real change.
#[derive(Default)]
struct Ewma(Option<f64>);

impl Ewma {
    fn push(&mut self, sample: u64) {
        let x = sample as f64;
        self.0 = Some(match self.0 {
            None => x,
            Some(prev) => 0.2 * x + 0.8 * prev,
        });
    }

    fn eta(&self, remaining: u64) -> Option<Duration> {
        match self.0 {
            Some(r) if r >= 1.0 => Some(Duration::from_secs_f64(remaining as f64 / r)),
            _ if remaining == 0 => Some(Duration::ZERO),
            _ => None,
        }
    }
}

/// 3s, 4m05s, 1h02m03s, 2d03h04m
pub fn clock(d: Duration) -> String {
    let s = d.as_secs();
    let (days, h, m, sec) = (s / 86400, s % 86400 / 3600, s % 3600 / 60, s % 60);
    if days > 0 {
        format!("{days}d{h:02}h{m:02}m")
    } else if h > 0 {
        format!("{h}h{m:02}m{sec:02}s")
    } else if m > 0 {
        format!("{m}m{sec:02}s")
    } else {
        format!("{sec}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clocks() {
        assert_eq!(clock(Duration::from_secs(3)), "3s");
        assert_eq!(clock(Duration::from_secs(245)), "4m05s");
        assert_eq!(clock(Duration::from_secs(3723)), "1h02m03s");
        assert_eq!(
            clock(Duration::from_secs(2 * 86400 + 3 * 3600 + 4 * 60)),
            "2d03h04m"
        );
    }

    fn track() -> Track {
        Track {
            label: String::new(),
            path: None,
            verifying: false,
            gid: None,
            total: 1 << 30,
            done: 0,
            resumed: 0,
            last_done: 0,
            last_speed: 0,
            last_at: None,
            speed: 0,
            rate: Ewma::default(),
            state: St::Active,
            bar: None,
            started: None,
            torrent: false,
            files: 1,
        }
    }

    #[test]
    fn resume_jump_is_not_counted_as_transferred() {
        let mut t = track();
        // first poll: aria2 says 0 even though 500 MiB are on disk
        t.observe();
        // next poll: the saved progress appears, plus a bit of real download
        t.last_at = Some(Instant::now() - Duration::from_millis(250));
        t.done = (500 << 20) + (2 << 20);
        t.speed = 8 << 20;
        t.observe();
        assert!(t.session() < 4 << 20, "session {}", t.session());
        // steady downloading afterwards counts in full
        t.last_at = Some(Instant::now() - Duration::from_secs(1));
        t.done += 8 << 20;
        t.observe();
        assert!(
            t.session() >= 10 << 20 && t.session() < 12 << 20,
            "session {}",
            t.session()
        );
    }

    #[test]
    fn fresh_download_counts_everything() {
        let mut t = track();
        t.observe();
        for _ in 0..8 {
            t.last_at = Some(Instant::now() - Duration::from_millis(250));
            t.speed = 40 << 20;
            t.done += 10 << 20;
            t.observe();
        }
        assert_eq!(t.session(), 80 << 20);
    }

    #[test]
    fn ewma_eta() {
        let mut e = Ewma::default();
        assert_eq!(e.eta(100), None);
        e.push(10);
        assert_eq!(e.eta(100), Some(Duration::from_secs(10)));
        e.push(0);
        assert_eq!(e.eta(80), Some(Duration::from_secs(10)));
    }
}
