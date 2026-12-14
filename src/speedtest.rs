//! Rank an item's storage nodes by measured throughput.

use std::time::{Duration, Instant};

use console::style;
use reqwest::header::RANGE;

use crate::meta::Item;
use crate::ui;

pub struct Ranked {
    pub server: String,
    pub bytes_per_sec: f64,
}

/// Fetch up to 256 MiB of `path` from each node in turn for `secs` seconds.
/// Nodes are tested one at a time so they don't split the link between them.
pub async fn rank(
    client: &reqwest::Client,
    item: &Item,
    servers: &[String],
    path: &str,
    secs: f64,
    quiet: bool,
) -> Vec<Ranked> {
    let mut out = Vec::new();
    crate::info!(
        quiet,
        "{} {} {}",
        style("testing").bold(),
        item.id,
        style(format!("({secs}s per node, {path})")).dim()
    );
    for server in servers {
        let pb = ui::spinner(quiet, format!("{server:<28} connecting"));
        let url = item.node_url(server, path);
        match measure(client, &url, secs, |bps| {
            pb.set_message(format!("{server:<28} {}", ui::mib_s(bps)))
        })
        .await
        {
            Ok(bps) => {
                pb.finish_and_clear();
                crate::info!(quiet, "  {server:<28} {}", style(ui::mib_s(bps)).bold());
                out.push(Ranked {
                    server: server.clone(),
                    bytes_per_sec: bps,
                });
            }
            Err(why) => {
                pb.finish_and_clear();
                crate::info!(
                    quiet,
                    "  {server:<28} {}",
                    style(format!("{why}, skipping")).red()
                );
            }
        }
    }
    out.sort_by(|a, b| b.bytes_per_sec.total_cmp(&a.bytes_per_sec));
    out
}

async fn measure(
    client: &reqwest::Client,
    url: &str,
    secs: f64,
    on_tick: impl Fn(f64),
) -> Result<f64, String> {
    let start = Instant::now();
    let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(secs);
    let resp = tokio::time::timeout_at(
        deadline,
        client.get(url).header(RANGE, "bytes=0-268435455").send(),
    )
    .await
    .map_err(|_| "timed out".to_string())?
    .map_err(|e| short_err(&e))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    let mut resp = resp;
    let mut got: u64 = 0;
    let mut last_tick = Instant::now();
    // measure from first byte so connection setup doesn't dominate short tests
    let mut first_byte: Option<Instant> = None;
    loop {
        match tokio::time::timeout_at(deadline, resp.chunk()).await {
            Err(_) => break,       // out of time
            Ok(Ok(None)) => break, // whole file fetched
            Ok(Ok(Some(c))) => {
                first_byte.get_or_insert_with(Instant::now);
                got += c.len() as u64;
                if last_tick.elapsed() > Duration::from_millis(150) {
                    last_tick = Instant::now();
                    on_tick(got as f64 / first_byte.unwrap().elapsed().as_secs_f64().max(1e-3));
                }
            }
            Ok(Err(e)) if got == 0 => return Err(short_err(&e)),
            Ok(Err(_)) => break,
        }
    }
    let t0 = first_byte.unwrap_or(start);
    Ok(got as f64 / t0.elapsed().as_secs_f64().max(1e-3))
}

fn short_err(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "timed out".into()
    } else if e.is_connect() {
        "connect failed".into()
    } else {
        e.to_string()
    }
}
