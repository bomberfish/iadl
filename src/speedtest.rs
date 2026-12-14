//! Rank an item's storage nodes by measured throughput.
//!
//! The bytes fetched while testing aren't thrown away: when given a
//! destination, each node's test continues the file where the previous one
//! stopped, and aria2 (with --continue and no control file) resumes from the
//! end of that prefix. MD5 verification at the end covers the stitched file.

use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use console::style;
use indicatif::HumanBytes;
use reqwest::StatusCode;
use reqwest::header::{CONTENT_RANGE, RANGE};

use crate::meta::Item;
use crate::ui;

/// Most each node is asked for; the test usually ends on time first.
const PROBE_BYTES: u64 = 256 * 1024 * 1024;

pub struct Ranked {
    pub server: String,
    pub bytes_per_sec: f64,
}

/// Where to keep what the test downloads.
pub struct Keep {
    pub dest: PathBuf,
    pub size: Option<u64>,
}

/// Fetch from each node in turn for `secs` seconds. Nodes are tested one at a
/// time so they don't split the link between them.
pub async fn rank(
    client: &reqwest::Client,
    item: &Item,
    servers: &[String],
    path: &str,
    secs: f64,
    quiet: bool,
    keep: Option<Keep>,
) -> Vec<Ranked> {
    let mut out = Vec::new();
    crate::info!(
        quiet,
        "{} {} {}",
        style("testing").bold(),
        item.id,
        style(format!("({secs}s per node, {path})")).dim()
    );

    // where the kept prefix currently ends
    let mut offset = keep
        .as_ref()
        .and_then(|k| std::fs::metadata(&k.dest).ok())
        .map(|m| m.len())
        .unwrap_or(0);
    let start_offset = offset;
    let mut file: Option<File> = None;

    for server in servers {
        let pb = ui::spinner(quiet, format!("{server:<28} connecting"));
        let url = item.node_url(server, path);

        let writable = keep.as_ref().filter(|k| k.size.is_none_or(|s| offset < s));
        if let (Some(k), None) = (writable, &file) {
            file = open_at(&k.dest, offset);
        }
        let sink = if writable.is_some() {
            file.as_mut().map(|f| (f, offset))
        } else {
            None
        };

        let res = measure(client, &url, secs, sink, |bps| {
            pb.set_message(format!("{server:<28} {}", ui::mib_s(bps)))
        })
        .await;
        pb.finish_and_clear();
        match res {
            Ok(m) => {
                offset += m.kept;
                crate::info!(
                    quiet,
                    "  {server:<28} {}",
                    style(ui::mib_s(m.bytes_per_sec)).bold()
                );
                out.push(Ranked {
                    server: server.clone(),
                    bytes_per_sec: m.bytes_per_sec,
                });
            }
            Err(why) => {
                crate::info!(
                    quiet,
                    "  {server:<28} {}",
                    style(format!("{why}, skipping")).red()
                );
            }
        }
    }

    if let Some(k) = &keep {
        if offset > start_offset {
            crate::info!(
                quiet,
                "  {}",
                style(format!(
                    "kept {} from the test; aria2 picks up from there",
                    HumanBytes(offset - start_offset)
                ))
                .dim()
            );
        } else if start_offset == 0 && file.is_some() {
            let _ = std::fs::remove_file(&k.dest); // nothing landed; don't leave an empty file
        }
    }
    out.sort_by(|a, b| b.bytes_per_sec.total_cmp(&a.bytes_per_sec));
    out
}

fn open_at(dest: &PathBuf, offset: u64) -> Option<File> {
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir).ok()?;
    }
    let f = File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dest)
        .ok()?;
    // anything past the prefix is untrustworthy; there is none unless the file shrank under us
    f.set_len(offset).ok()?;
    Some(f)
}

struct Measured {
    bytes_per_sec: f64,
    /// Bytes appended to the destination.
    kept: u64,
}

async fn measure(
    client: &reqwest::Client,
    url: &str,
    secs: f64,
    sink: Option<(&mut File, u64)>,
    on_tick: impl Fn(f64),
) -> Result<Measured, String> {
    let start = Instant::now();
    let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(secs);
    let from = sink.as_ref().map(|(_, o)| *o).unwrap_or(0);
    let range = format!("bytes={from}-{}", from + PROBE_BYTES - 1);
    let resp = tokio::time::timeout_at(deadline, client.get(url).header(RANGE, range).send())
        .await
        .map_err(|_| "timed out".to_string())?
        .map_err(|e| short_err(&e))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }

    // only append if the body really starts where the file ends
    let aligned = match resp.status() {
        StatusCode::PARTIAL_CONTENT => resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with(&format!("bytes {from}-"))),
        _ => from == 0,
    };
    let mut sink = sink.filter(|_| aligned).map(|(f, _)| f);

    let mut resp = resp;
    let mut got: u64 = 0;
    let mut kept: u64 = 0;
    let mut last_tick = Instant::now();
    // measure from first byte so connection setup doesn't dominate short tests
    let mut first_byte: Option<Instant> = None;
    loop {
        match tokio::time::timeout_at(deadline, resp.chunk()).await {
            Err(_) => break,       // out of time
            Ok(Ok(None)) => break, // whole range fetched
            Ok(Ok(Some(c))) => {
                first_byte.get_or_insert_with(Instant::now);
                got += c.len() as u64;
                if let Some(f) = sink.as_mut() {
                    // a plain write per chunk: if we're killed, the file is still a clean prefix
                    if f.write_all(&c).is_ok() {
                        kept += c.len() as u64;
                    } else {
                        sink = None;
                    }
                }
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
    Ok(Measured {
        bytes_per_sec: got as f64 / t0.elapsed().as_secs_f64().max(1e-3),
        kept,
    })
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
