//! Running aria2c: either as a quiet RPC-driven backend with our own progress
//! display, or handed the terminal outright (--progress aria2).

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use console::style;
use indicatif::{
    HumanBytes, HumanDuration, MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle,
};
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
        format!("--allow-overwrite={}", cli.overwrite),
        "--uri-selector=adaptive".into(),
        "--remote-time=true".into(),
        "--disk-cache=64M".into(),
        "--summary-interval=0".into(),
        "--console-log-level=warn".into(),
        "--follow-torrent=true".into(),
        "--bt-save-metadata=false".into(),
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
    pub bytes: u64,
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
        let mut child = Command::new(bin)
            .args(global)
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
            // own process group: ^C comes to us, and we shut aria2 down cleanly
            .process_group(0)
            .kill_on_drop(true)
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
    gid: Option<String>,
    total: u64,
    done: u64,
    speed: u64,
    state: St,
    bar: Option<ProgressBar>,
    started: Option<Instant>,
    torrent: bool,
    files: usize,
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
) -> Result<Outcome> {
    let backend = Backend::start(bin, global).await?;
    let t0 = Instant::now();
    let mut out = Outcome::default();

    let mp = MultiProgress::with_draw_target(match display {
        Display::Bars => ProgressDrawTarget::stderr_with_hz(8),
        _ => ProgressDrawTarget::hidden(),
    });
    let total_bar = mp.add(ProgressBar::new(0));
    total_bar.set_style(
        ProgressStyle::with_template(
            "{spinner:.green} {prefix:<44.bold} {bar:28.green/black.bright} {bytes:>10} / {total_bytes:<10} {msg}",
        )
        .unwrap()
        .tick_strings(BRAILLE)
        .progress_chars("━╸━"),
    );
    if display == Display::Bars {
        total_bar.enable_steady_tick(Duration::from_millis(80));
    }
    let file_style = ProgressStyle::with_template(
        "  {spinner:.cyan} {prefix:<42} {bar:28.cyan/black.bright} {bytes:>10} / {total_bytes:<10} {msg}",
    )
    .unwrap()
    .tick_strings(BRAILLE)
    .progress_chars("━╸━");

    let mut tracks: Vec<Track> = Vec::with_capacity(jobs.len());
    for job in jobs {
        let mut t = Track {
            label: job.label.clone(),
            gid: None,
            total: job.size.unwrap_or(0),
            done: 0,
            speed: 0,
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
    let mut last_plain = Instant::now();
    let mut last_plain_done = u64::MAX;
    let mut last_json = Instant::now();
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
        let results = match backend.rpc.multicall(calls).await {
            Ok(r) => r,
            Err(_) => continue, // transient; the child-exit arm catches real deaths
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
            match s["status"].as_str().unwrap_or("") {
                "active" => {
                    if t.state == St::Pending {
                        t.state = St::Active;
                        t.started = Some(Instant::now());
                        if display == Display::Bars {
                            let pb = mp.insert_before(&total_bar, ProgressBar::new(t.total));
                            pb.set_style(file_style.clone());
                            pb.set_prefix(shorten(&t.label, 42));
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
                        let msg = if verifying {
                            "verifying".to_string()
                        } else if t.torrent && s["seeder"] == "true" {
                            format!("seeding, {} peers", num("connections"))
                        } else if t.torrent {
                            format!(
                                "{}/s  {} seeds {} conns",
                                HumanBytes(t.speed),
                                num("numSeeders"),
                                num("connections")
                            )
                        } else {
                            format!("{}/s  {} conns", HumanBytes(t.speed), num("connections"))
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
                    out.bytes += t.total;
                    finish_bar(&mp, t);
                    let secs = t.started.map(|s| s.elapsed().as_secs_f64()).unwrap_or(0.0);
                    match display {
                        Display::Bars | Display::Plain => {
                            let _ = mp_or_eprint(
                                &mp,
                                display,
                                format!(
                                    "{} {}  {}",
                                    style("done ").green(),
                                    t.label,
                                    style(format!(
                                        "{}, {}",
                                        HumanBytes(t.total),
                                        avg(t.total, secs)
                                    ))
                                    .dim()
                                ),
                            );
                        }
                        Display::Json => event(
                            json!({"event": "done", "label": t.label, "bytes": t.total, "secs": secs}),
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
        let eta = (speed > 0).then(|| Duration::from_secs(total.saturating_sub(done) / speed));
        match display {
            Display::Bars => {
                total_bar.set_length(total);
                total_bar.set_position(done);
                total_bar.set_prefix(format!("total  {finished}/{nfiles} files"));
                total_bar.set_message(match eta {
                    Some(e) => format!("{}/s  eta {}", HumanBytes(speed), HumanDuration(e)),
                    None => format!("{}/s", HumanBytes(speed)),
                });
            }
            Display::Plain
                if last_plain.elapsed() >= Duration::from_secs(5)
                    && (done != last_plain_done
                        || last_plain.elapsed() >= Duration::from_secs(60)) =>
            {
                last_plain = Instant::now();
                last_plain_done = done;
                let pct = if total > 0 {
                    done as f64 * 100.0 / total as f64
                } else {
                    0.0
                };
                eprintln!(
                    "{}",
                    style(format!(
                        "      {pct:5.1}%  {} / {}  {}/s  {finished}/{} files",
                        HumanBytes(done),
                        HumanBytes(total),
                        HumanBytes(speed),
                        nfiles
                    ))
                    .dim()
                );
            }
            Display::Json if last_json.elapsed() >= Duration::from_secs(1) => {
                last_json = Instant::now();
                event(
                    json!({"event": "progress", "completed": done, "total": total, "speed": speed,
                             "files_done": finished, "files": nfiles}),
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
    out.elapsed = t0.elapsed();
    if out.interrupted {
        // count what got done before the interrupt
        out.bytes += tracks
            .iter()
            .filter(|t| t.state == St::Active)
            .map(|t| t.done)
            .sum::<u64>();
    }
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
    let mut s = format!(
        "{} {} file{}, {} in {} ({})",
        style("fetched").bold(),
        out.done,
        if out.done == 1 { "" } else { "s" },
        HumanBytes(out.bytes),
        HumanDuration(out.elapsed),
        avg(out.bytes, out.elapsed.as_secs_f64()),
    );
    if skipped > 0 {
        s += &format!(", {skipped} already present");
    }
    if out.failed > 0 {
        s += &format!(", {}", style(format!("{} failed", out.failed)).red().bold());
    }
    s
}
