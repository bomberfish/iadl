//! iadl - The Internet Archive Downloader

mod aria;
mod auth;
mod cli;
mod meta;
mod picker;
mod plan;
mod select;
mod speedtest;
mod target;
mod torrent;
mod tty;
mod ui;

use std::collections::HashMap;
use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser};
use console::style;
use indicatif::HumanBytes;
use reqwest::header::{COOKIE, HeaderMap, HeaderValue};

use crate::cli::{Cli, ColorWhen, NodeMode, ProgressMode};
use crate::meta::{IaFile, Item};
use crate::plan::{Job, Kind, dir_str};
use crate::target::Target;
use crate::torrent::Torrent;

/// Set while aria2 owns the download and handles ^C itself (gracefully).
pub static DOWNLOADING: AtomicBool = AtomicBool::new(false);

pub const USER_AGENT: &str = concat!("iadl/", env!("CARGO_PKG_VERSION"), " (+aria2)");

/// Exit early with a specific status.
#[derive(Debug)]
struct Exit(u8);
impl std::fmt::Display for Exit {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "exit {}", self.0)
    }
}
impl std::error::Error for Exit {}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let color = match cli.color {
        ColorWhen::Always => Some(true),
        ColorWhen::Never => Some(false),
        ColorWhen::Auto => std::env::var_os("NO_COLOR").is_some().then_some(false),
    };
    if let Some(c) = color {
        console::set_colors_enabled(c);
        console::set_colors_enabled_stderr(c);
    }
    if let Some(shell) = cli.completions {
        clap_complete::generate(shell, &mut Cli::command(), "ia", &mut std::io::stdout());
        return ExitCode::SUCCESS;
    }
    match run(cli).await {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            if let Some(Exit(code)) = e.downcast_ref::<Exit>() {
                return ExitCode::from(*code);
            }
            eprintln!("{} {e:#}", style("error:").red().bold());
            ExitCode::from(1)
        }
    }
}

/// One item's worth of resolved selection.
struct Chosen {
    item: Item,
    /// Indices into item.files.
    files: Vec<usize>,
    /// Paths that aren't in the file list (e.g. members of a zip); fetched via redirect.
    loose_paths: Vec<String>,
    /// Download straight into DIR (single file given by link) rather than DIR/<id>.
    loose: bool,
    torrent: bool,
}

async fn run(cli: Cli) -> Result<u8> {
    // Before aria2 is running, ^C means stop right now: put the terminal back
    // and go. (The speed test writes plain prefixes, so its file stays usable.)
    tokio::spawn(async {
        loop {
            if tokio::signal::ctrl_c().await.is_err() {
                return;
            }
            if !DOWNLOADING.load(Ordering::SeqCst) {
                tty::restore();
                if std::io::stderr().is_terminal() {
                    eprint!("\r\x1b[2K");
                }
                eprintln!("{}", style("interrupted").yellow());
                std::process::exit(130);
            }
        }
    });

    let targets = match collect_targets(&cli.targets) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{} {e:#}", style("error:").red().bold());
            return Err(Exit(2).into());
        }
    };
    if targets.is_empty() {
        bail!("no targets");
    }

    let need_aria = !cli.list && !cli.dry_run;
    if need_aria {
        which::which(&cli.aria2c).with_context(|| {
            format!(
                "{} not found; install aria2 (e.g. brew install aria2) or pass --aria2c",
                cli.aria2c.display()
            )
        })?;
    }

    let cookie = auth::cookie(&cli);
    let client = http_client(cookie.as_deref())?;
    let interactive_ok = std::io::stderr().is_terminal();

    let mut items: HashMap<String, Item> = HashMap::new();
    let mut chosen: Vec<Chosen> = Vec::new();
    let mut listed: Vec<(String, IaFile)> = Vec::new();

    for t in &targets {
        let item = match items.remove(&t.id) {
            Some(i) => i,
            None => {
                let sp = ui::spinner(cli.quiet, format!("fetching metadata for {}", t.id));
                let r = meta::fetch(&client, &t.id).await;
                sp.finish_and_clear();
                r?
            }
        };

        if cli.list {
            let filters = select::Filters::from_cli(&cli)?;
            for f in &item.files {
                let in_scope = match &t.path {
                    Some(p) => f.name == *p || f.name.starts_with(&format!("{p}/")),
                    None => true,
                };
                if in_scope && filters.matches(f) {
                    listed.push((item.id.clone(), f.clone()));
                }
            }
            items.insert(t.id.clone(), item);
            continue;
        }

        match choose(&cli, item, t, interactive_ok)? {
            Some(c) => chosen.push(c),
            None => continue,
        }
    }

    if cli.list {
        print_list(&listed, cli.json)?;
        return Ok(0);
    }
    if chosen.is_empty() {
        crate::info!(cli.quiet, "nothing selected");
        return Ok(4);
    }

    // keystrokes from here on would only scribble over spinners and bars
    let mut no_echo = (std::io::stderr().is_terminal() && cli.progress != ProgressMode::Aria2)
        .then(tty::no_echo)
        .flatten();

    // ---- build the plan
    let mut jobs: Vec<Job> = Vec::new();
    let mut skipped = 0usize;
    for c in &chosen {
        let (j, s) = plan_item(&cli, &client, c, cookie.as_deref()).await?;
        jobs.extend(j);
        skipped += s;
    }

    if cli.dry_run {
        let mut out = std::io::stdout().lock();
        if cli.json {
            let v: Vec<_> = jobs.iter().map(Job::to_json).collect();
            writeln!(out, "{}", serde_json::to_string_pretty(&v)?)?;
        } else {
            out.write_all(plan::input_file(&jobs, |_| None).as_bytes())?;
        }
        return Ok(0);
    }

    if jobs.is_empty() {
        crate::info!(
            cli.quiet,
            "nothing to do ({skipped} file{} already present)",
            if skipped == 1 { "" } else { "s" }
        );
        return Ok(0);
    }

    // ---- download
    let global = aria::global_opts(&cli);
    let display = match (cli.progress, cli.quiet) {
        (ProgressMode::Aria2, _) => {
            drop(no_echo.take());
            DOWNLOADING.store(true, Ordering::SeqCst);
            let code = aria::run_exec(&cli.aria2c, &global, &jobs).await?;
            return Ok(if code == 0 {
                0
            } else if code == 130 || code == 7 {
                130
            } else {
                3
            });
        }
        (ProgressMode::Json, _) => aria::Display::Json,
        (_, true) | (ProgressMode::None, _) => aria::Display::None,
        (ProgressMode::Bars, _) => aria::Display::Bars,
        (ProgressMode::Plain, _) => aria::Display::Plain,
        (ProgressMode::Auto, _) => {
            if std::io::stderr().is_terminal() {
                aria::Display::Bars
            } else {
                aria::Display::Plain
            }
        }
    };
    DOWNLOADING.store(true, Ordering::SeqCst);
    let every = (cli.summary_interval > 0).then(|| Duration::from_secs(cli.summary_interval));
    let out = aria::run_rpc(&cli.aria2c, &global, &jobs, display, every).await?;
    drop(no_echo);
    if display == aria::Display::Json {
        println!(
            "{}",
            serde_json::json!({"event": "summary", "done": out.done, "failed": out.failed, "skipped": skipped,
                               "bytes": out.bytes, "resumed": out.resumed, "secs": out.elapsed.as_secs_f64(), "interrupted": out.interrupted})
        );
    } else if !cli.quiet || out.failed > 0 {
        eprintln!("{}", aria::summary(&out, skipped));
    }
    Ok(if out.interrupted {
        130
    } else if out.failed > 0 {
        3
    } else {
        0
    })
}

fn collect_targets(raw: &[String]) -> Result<Vec<Target>> {
    let mut v = Vec::new();
    for r in raw {
        if r == "-" {
            for line in std::io::stdin().lock().lines() {
                let line = line?;
                let line = line.trim();
                if !line.is_empty() && !line.starts_with('#') {
                    v.push(target::parse(line)?);
                }
            }
        } else {
            v.push(target::parse(r)?);
        }
    }
    Ok(v)
}

fn http_client(cookie: Option<&str>) -> Result<reqwest::Client> {
    let mut headers = HeaderMap::new();
    if let Some(c) = cookie {
        let mut v = HeaderValue::from_str(c).context("bad cookie value")?;
        v.set_sensitive(true);
        headers.insert(COOKIE, v);
    }
    Ok(reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .default_headers(headers)
        .connect_timeout(Duration::from_secs(15))
        .build()?)
}

/// Work out which files of an item to fetch, interactively or from flags.
fn choose(cli: &Cli, item: Item, t: &Target, interactive_ok: bool) -> Result<Option<Chosen>> {
    let filters = select::Filters::from_cli(cli)?;
    let has_torrent = item.torrent_file().is_some();

    // a download link to one file: no questions asked
    if let Some(p) = &t.path
        && let Some(i) = item.files.iter().position(|f| f.name == *p)
    {
        return Ok(Some(Chosen {
            item,
            files: vec![i],
            loose_paths: vec![],
            loose: true,
            torrent: cli.torrent,
        }));
    }

    // a whole item, or a directory inside one
    let candidates: Vec<usize> = match &t.path {
        None => (0..item.files.len()).collect(),
        Some(p) => {
            let prefix = format!("{p}/");
            let v: Vec<usize> = (0..item.files.len())
                .filter(|&i| item.files[i].name.starts_with(&prefix))
                .collect();
            if v.is_empty() {
                // not in the file list: maybe a member of an archive (x.zip/inner.txt). let IA sort it out.
                return Ok(Some(Chosen {
                    item,
                    files: vec![],
                    loose_paths: vec![p.clone()],
                    loose: true,
                    torrent: false,
                }));
            }
            v
        }
    };

    let matched: Vec<usize> = candidates
        .iter()
        .copied()
        .filter(|&i| filters.matches(&item.files[i]))
        .collect();
    let use_picker = !cli.has_selection_flags() || cli.interactive;

    let (files, torrent) = if use_picker {
        if !interactive_ok {
            bail!(
                "{} is an item; pick files with --all, --glob, --format or --source (no terminal for the picker)",
                item.id
            );
        }
        let preselect = if cli.has_selection_flags() {
            matched
        } else {
            vec![]
        };
        let picked = picker::run(
            &item,
            picker::Options {
                candidates,
                preselect,
                torrent_available: has_torrent,
                torrent: cli.torrent,
            },
        )?;
        match picked {
            Some(p) => (p.files, p.torrent),
            None => {
                crate::info!(cli.quiet, "{}: cancelled", item.id);
                return Ok(None);
            }
        }
    } else {
        if matched.is_empty() {
            eprintln!(
                "{}",
                ui::warn(&format!("{}: no files match the selection", item.id))
            );
            return Ok(None);
        }
        (matched, cli.torrent)
    };

    Ok(Some(Chosen {
        item,
        files,
        loose_paths: vec![],
        loose: false,
        torrent,
    }))
}

/// Turn a choice into aria2 jobs. Returns (jobs, files skipped as already present).
async fn plan_item(
    cli: &Cli,
    client: &reqwest::Client,
    c: &Chosen,
    cookie: Option<&str>,
) -> Result<(Vec<Job>, usize)> {
    let item = &c.item;
    let out_for = |name: &str| -> String {
        if c.loose {
            name.rsplit('/').next().unwrap_or(name).to_string()
        } else if cli.no_item_dir {
            name.to_string()
        } else {
            format!("{}/{name}", item.id)
        }
    };

    // A torrent download keeps one control file for the whole item and
    // creates its files at full size up front, so while that control file is
    // around, a full-size file proves nothing.
    let torrent_ctl = cli.dir.join(format!("{}.aria2", item.id));
    let mut torrent_partial = torrent_ctl.exists();
    if torrent_partial && cli.overwrite {
        if !cli.dry_run {
            let _ = std::fs::remove_file(&torrent_ctl);
        }
        torrent_partial = false;
    }
    let mut held = 0;

    // drop files that are already complete
    let mut skipped = 0;
    let mut todo: Vec<&IaFile> = Vec::new();
    for &i in &c.files {
        let f = &item.files[i];
        let out = out_for(&f.name);
        if cli.overwrite {
            // start clean; with no file and no control file aria2 fetches from zero
            if !cli.dry_run {
                let _ = std::fs::remove_file(cli.dir.join(&out));
                let _ = std::fs::remove_file(cli.dir.join(format!("{out}.aria2")));
            }
        } else if torrent_partial {
            // only aria2's torrent mode can tell what's done in these
            if !c.torrent && cli.dir.join(&out).exists() {
                held += 1;
                continue;
            }
        } else if is_complete(&cli.dir, &out, f.size) {
            skipped += 1;
            continue;
        }
        if f.private && cookie.is_none() {
            eprintln!(
                "{}",
                ui::warn(&format!(
                    "{}/{} is restricted; without credentials (--cookie, or `ia configure`) this will likely fail",
                    item.id, f.name
                ))
            );
        }
        todo.push(f);
    }
    if skipped > 0 {
        crate::info!(
            cli.quiet,
            "{} {skipped} file{} already present in {}",
            style("skip").dim(),
            if skipped == 1 { "" } else { "s" },
            cli.dir.display()
        );
    }

    if held > 0 {
        eprintln!(
            "{}",
            ui::warn(&format!(
                "{held} file{} of {} belong to an unfinished torrent download ({}); \
                 run with -T to resume, or --overwrite to start over. Skipping {}.",
                if held == 1 { "" } else { "s" },
                item.id,
                torrent_ctl.display(),
                if held == 1 { "it" } else { "them" },
            ))
        );
    }

    let mut jobs = Vec::new();
    let mut http: Vec<&IaFile> = Vec::new();
    let tfile = item.torrent_file();

    // ---- torrent part
    if c.torrent && !todo.is_empty() {
        match tfile {
            None => {
                eprintln!(
                    "{}",
                    ui::warn(&format!("{} has no torrent; downloading directly", item.id))
                );
                http = todo.clone();
            }
            Some(tf) => {
                let url = item.redirect_url(&tf.name);
                let sp = ui::spinner(cli.quiet, format!("fetching torrent for {}", item.id));
                let bytes = client
                    .get(&url)
                    .send()
                    .await
                    .and_then(|r| r.error_for_status());
                let bytes = match bytes {
                    Ok(r) => r
                        .bytes()
                        .await
                        .map(|b| b.to_vec())
                        .map_err(anyhow::Error::from),
                    Err(e) => Err(e.into()),
                };
                sp.finish_and_clear();
                let parsed = bytes.and_then(|b| Torrent::parse(&b).map(|t| (b, t)));
                match parsed {
                    Err(e) => {
                        eprintln!(
                            "{}",
                            ui::warn(&format!(
                                "{}: couldn't use torrent ({e:#}); downloading directly",
                                item.id
                            ))
                        );
                        http = todo.clone();
                    }
                    Ok((bytes, tor)) => {
                        let mut select = Vec::new();
                        let mut index_out = Vec::new();
                        let mut size = 0u64;
                        let mut outs: Vec<String> = Vec::new();
                        for f in &todo {
                            match tor.index_of(&f.name, f.size) {
                                Some(idx) => {
                                    select.push(idx);
                                    size += f.size.unwrap_or(tor.files[idx - 1].1);
                                    let want = out_for(&f.name);
                                    outs.push(want.clone());
                                    if want != tor.default_out(idx) {
                                        index_out.push((idx, want));
                                    }
                                }
                                None => http.push(f),
                            }
                        }
                        if !http.is_empty() {
                            crate::info!(
                                cli.quiet,
                                "{} {} file{} not in {}'s torrent (or changed since); fetching those directly",
                                style("note:").dim(),
                                http.len(),
                                if http.len() == 1 { "" } else { "s" },
                                item.id
                            );
                        }
                        if !select.is_empty() {
                            let n = select.len();
                            // swap IA's baked-in (often stale) web seeds for live nodes
                            let seeds = web_seeds(cli, item);
                            let bytes = match torrent::with_web_seeds(&bytes, &seeds) {
                                Some(b) if !seeds.is_empty() => b,
                                _ => bytes,
                            };
                            // aria2 makes placeholders for unselected files; note which are new
                            let chosen_idx: std::collections::HashSet<usize> =
                                select.iter().copied().collect();
                            let mut cleanup: Vec<std::path::PathBuf> = (1..=tor.files.len())
                                .filter(|i| !chosen_idx.contains(i))
                                .map(|i| cli.dir.join(tor.default_out(i)))
                                .filter(|p| !p.exists())
                                .collect();
                            // plus directories that only exist to hold them (deepest first)
                            let mut dirs: Vec<std::path::PathBuf> = Vec::new();
                            for p in &cleanup {
                                let mut d = p.parent();
                                while let Some(x) = d {
                                    if x == cli.dir || x.exists() || dirs.iter().any(|y| y == x) {
                                        break;
                                    }
                                    dirs.push(x.to_path_buf());
                                    d = x.parent();
                                }
                            }
                            dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
                            cleanup.extend(dirs);
                            // aria2 would drop its control file on a clean exit; we kill it instead
                            let control = cli.dir.join(format!("{}.aria2", tor.name));
                            // With a control file aria2 resumes from its record of finished
                            // pieces. Without one, data already on disk (say from a direct
                            // download) has to be hashed so it isn't fetched or clobbered again.
                            let rehash = !control.exists()
                                && outs.iter().any(|o| {
                                    std::fs::metadata(cli.dir.join(o)).is_ok_and(|m| m.len() > 0)
                                });
                            cleanup.push(control);
                            let mut opts = vec![("dir".into(), dir_str(&cli.dir))];
                            if n < tor.files.len() {
                                select.sort_unstable();
                                opts.push(("select-file".into(), compress_ranges(&select)));
                            }
                            for (idx, path) in index_out {
                                opts.push(("index-out".into(), format!("{idx}={path}")));
                            }
                            if rehash {
                                opts.push(("check-integrity".into(), "true".into()));
                            }
                            if let Some(ck) = cookie {
                                opts.push(("header".into(), format!("Cookie: {ck}")));
                            }
                            let label = if n == 1 {
                                todo.iter()
                                    .find(|f| {
                                        tor.index_of(&f.name, f.size) == select.first().copied()
                                    })
                                    .map(|f| format!("{} (torrent)", f.name))
                                    .unwrap_or_else(|| format!("{} (torrent)", item.id))
                            } else {
                                format!("{} (torrent, {n} files)", item.id)
                            };
                            jobs.push(Job {
                                label,
                                kind: Kind::Torrent {
                                    url,
                                    bytes,
                                    files: n,
                                    cleanup,
                                },
                                size: Some(size),
                                opts,
                            });
                        }
                    }
                }
            }
        }
    } else {
        http = todo.clone();
        if tfile.is_some() && !cli.no_hints && !cli.quiet && !http.is_empty() {
            eprintln!(
                "{}",
                ui::hint(&format!(
                    "{} has a torrent; -T fetches over BitTorrent with IA web seeds (--no-hints to silence)",
                    item.id
                ))
            );
        }
    }

    // ---- direct part
    if !http.is_empty() || !c.loose_paths.is_empty() {
        let servers = pick_servers(cli, client, item, &http, &out_for).await;
        let n = servers.len().max(1) as u32;
        for f in &http {
            let uris: Vec<String> = if servers.is_empty() {
                vec![item.redirect_url(&f.name)]
            } else {
                servers.iter().map(|s| item.node_url(s, &f.name)).collect()
            };
            let mut opts = vec![
                ("dir".into(), dir_str(&cli.dir)),
                ("out".into(), out_for(&f.name)),
                ("split".into(), (cli.connections * n).to_string()),
            ];
            if let (false, Some(md5)) = (cli.no_verify, &f.md5) {
                opts.push(("checksum".into(), format!("md5={md5}")));
            }
            if let Some(ck) = cookie {
                opts.push(("header".into(), format!("Cookie: {ck}")));
            }
            jobs.push(Job {
                label: f.name.clone(),
                kind: Kind::Http { uris },
                size: f.size,
                opts,
            });
        }
        for p in &c.loose_paths {
            let mut opts = vec![
                ("dir".into(), dir_str(&cli.dir)),
                ("out".into(), out_for(p)),
            ];
            if let Some(ck) = cookie {
                opts.push(("header".into(), format!("Cookie: {ck}")));
            }
            jobs.push(Job {
                label: p.clone(),
                kind: Kind::Http {
                    uris: vec![item.redirect_url(p)],
                },
                size: None,
                opts,
            });
        }
    }
    Ok((jobs, skipped))
}

/// Base URLs for BEP 19 web seeding: aria2 appends <id>/<path>.
fn web_seeds(cli: &Cli, item: &Item) -> Vec<String> {
    let hosts = if cli.force_nodes.is_empty() {
        item.servers(!cli.no_alternates)
    } else {
        cli.force_nodes.clone()
    };
    let mut v: Vec<String> = hosts
        .iter()
        .map(|h| {
            let parent = item
                .dir_for(h)
                .rsplit_once('/')
                .map(|(p, _)| p)
                .unwrap_or("");
            format!("https://{h}{parent}/")
        })
        .collect();
    v.push("https://archive.org/download/".into());
    v
}

/// Storage hosts to download from, best first. Empty means use archive.org redirects.
async fn pick_servers(
    cli: &Cli,
    client: &reqwest::Client,
    item: &Item,
    files: &[&IaFile],
    out_for: &dyn Fn(&str) -> String,
) -> Vec<String> {
    if !cli.force_nodes.is_empty() {
        return cli.force_nodes.clone();
    }
    let servers = item.servers(!cli.no_alternates);
    match cli.node_mode() {
        NodeMode::Redirect => return vec![],
        NodeMode::All => return servers,
        NodeMode::Fastest => {}
    }
    if servers.len() <= 1 {
        return servers;
    }
    let total: u64 = files.iter().filter_map(|f| f.size).sum();
    if total < cli.speedtest_min {
        return servers; // not worth testing; aria2's adaptive selector will sort it out
    }
    let probe = files
        .iter()
        .filter(|f| !f.private)
        .max_by_key(|f| f.size.unwrap_or(0))
        .or_else(|| files.first());
    let Some(probe) = probe else { return servers };

    // keep the test's bytes as the start of the real download, unless this is
    // a dry run or aria2 already has its own record of the file
    let keep = (!cli.dry_run)
        .then(|| {
            let out = out_for(&probe.name);
            let dest = cli.dir.join(&out);
            let has_ctl = cli.dir.join(format!("{out}.aria2")).exists();
            let len = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
            let sane = probe.size.is_none_or(|s| len <= s);
            (!has_ctl && sane).then_some(speedtest::Keep {
                dest,
                size: probe.size,
            })
        })
        .flatten();

    let ranked = speedtest::rank(
        client,
        item,
        &servers,
        &probe.name,
        cli.test_secs,
        cli.quiet,
        keep,
    )
    .await;
    match ranked.first() {
        Some(best) => {
            crate::info!(cli.quiet, "{} {}", style("using").bold(), best.server);
            vec![best.server.clone()]
        }
        None => {
            eprintln!(
                "{}",
                ui::warn("no node passed the speed test; falling back to archive.org redirects")
            );
            vec![]
        }
    }
}

fn is_complete(dir: &Path, out: &str, size: Option<u64>) -> bool {
    let p = dir.join(out);
    let ctl = dir.join(format!("{out}.aria2"));
    match (std::fs::metadata(&p), size) {
        (Ok(m), Some(s)) => m.is_file() && m.len() == s && !ctl.exists(),
        _ => false,
    }
}

/// [1,2,3,5,7,8] -> "1-3,5,7-8"
fn compress_ranges(v: &[usize]) -> String {
    let mut parts = Vec::new();
    let mut i = 0;
    while i < v.len() {
        let start = v[i];
        let mut end = start;
        while i + 1 < v.len() && v[i + 1] == end + 1 {
            i += 1;
            end = v[i];
        }
        parts.push(if start == end {
            start.to_string()
        } else {
            format!("{start}-{end}")
        });
        i += 1;
    }
    parts.join(",")
}

fn print_list(rows: &[(String, IaFile)], json: bool) -> Result<()> {
    let mut out = std::io::stdout().lock();
    if json {
        let v: Vec<_> = rows
            .iter()
            .map(|(id, f)| {
                let mut o = serde_json::to_value(f).unwrap();
                o["id"] = serde_json::json!(id);
                o["target"] = serde_json::json!(format!("{id}/{}", f.name));
                o
            })
            .collect();
        writeln!(out, "{}", serde_json::to_string_pretty(&v)?)?;
    } else if std::io::stdout().is_terminal() {
        let fw = rows
            .iter()
            .map(|(_, f)| f.format.len())
            .max()
            .unwrap_or(0)
            .min(28);
        for (id, f) in rows {
            let size = f
                .size
                .map(|s| HumanBytes(s).to_string())
                .unwrap_or_else(|| "-".into());
            writeln!(
                out,
                "{:>11}  {}  {}  {}{}",
                size,
                style(format!("{:<fw$}", f.format)).dim(),
                style(format!("{:<10}", f.source)).dim(),
                style(format!("{id}/")).dim(),
                f.name
            )?;
        }
    } else {
        for (id, f) in rows {
            writeln!(
                out,
                "{}\t{}\t{}\t{id}/{}",
                f.size.unwrap_or(0),
                f.format,
                f.source,
                f.name
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn ranges() {
        assert_eq!(super::compress_ranges(&[1, 2, 3, 5, 7, 8]), "1-3,5,7-8");
        assert_eq!(super::compress_ranges(&[4]), "4");
    }
}
