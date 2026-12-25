//! Optional config file with defaults for long options.
//!
//! The file is TOML, keyed by long option names (`torrent = false`,
//! `jobs = 8`, `aria2-opt = ["--max-overall-download-limit=20M"]`). Values are
//! turned back into flags and parsed by clap like anything else, so validation
//! and help text stay in one place. Precedence: command line, then environment
//! variables, then the config file, then built-in defaults.

use std::ffi::OsString;
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use clap::parser::ValueSource;
use clap::{ArgAction, ArgMatches, Command, CommandFactory, FromArgMatches};
use console::style;

use crate::cli::Cli;

/// Options that pick files or say what a run does; a default for these would
/// quietly change every run (skip the picker, clobber files, print instead of
/// downloading), so they stay on the command line.
const NOT_CONFIGURABLE: &[&str] = &[
    "all",
    "glob",
    "exclude",
    "format",
    "source",
    "interactive",
    "overwrite",
    "list",
    "dry-run",
    "completions",
    "config",
    "no-config",
    "help",
    "version",
];

/// Parse argv, fold in the config file, and resolve defaults that depend on
/// where a value came from. Exits on usage errors like `Cli::parse` would.
pub fn parse() -> Cli {
    let args: Vec<OsString> = std::env::args_os().collect();
    let cmd = Cli::command();
    let first = cmd.clone().get_matches_from(&args);

    let matches = match with_config(&cmd, &args, &first) {
        Ok(Some(m)) => m,
        Ok(None) => first,
        Err(e) => {
            eprintln!("{} {e:#}", style("error:").red().bold());
            std::process::exit(2);
        }
    };
    let mut cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());

    resolve_torrent(&mut cli, &matches);
    cli
}

/// Torrents are the default. -T and IA_TORRENT still work (IA_TORRENT=0 turns
/// them off); --no-torrent, from argv or the config file, wins over the env.
fn resolve_torrent(cli: &mut Cli, m: &ArgMatches) {
    cli.torrent = if cli.no_torrent {
        false
    } else if m.value_source("torrent") == Some(ValueSource::EnvVariable) {
        cli.torrent
    } else {
        true
    };
}

/// Where the config file is, and whether the user named it (then it must exist).
fn location(first: &ArgMatches) -> Option<(PathBuf, bool)> {
    if first.get_flag("no_config") {
        return None;
    }
    if let Some(p) = first.get_one::<PathBuf>("config") {
        return Some((expand_tilde(&p.to_string_lossy()).into(), true));
    }
    default_path().map(|p| (p, false))
}

pub fn default_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|x| !x.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".config")))?;
    Some(base.join("iadl/config.toml"))
}

/// Re-parse with the config's values in front of argv, or None with no config.
fn with_config(cmd: &Command, args: &[OsString], first: &ArgMatches) -> Result<Option<ArgMatches>> {
    let Some((path, named)) = location(first) else {
        return Ok(None);
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !named => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let table: toml::Table =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let injected =
        flags_from(cmd, &table, first).map_err(|e| anyhow!("{}: {e}", path.display()))?;
    if injected.is_empty() {
        return Ok(None);
    }

    // Check the config's flags on their own first, so a bad value is blamed on
    // the file rather than on the command line.
    let probe = std::iter::once(args[0].clone())
        .chain(injected.iter().cloned())
        .chain(std::iter::once(OsString::from("_")));
    if let Err(e) = cmd.clone().try_get_matches_from(probe) {
        let msg = e.to_string();
        let line = msg
            .lines()
            .next()
            .unwrap_or("")
            .trim_start_matches("error: ");
        bail!("{}: {line}", path.display());
    }

    let argv = std::iter::once(args[0].clone())
        .chain(injected)
        .chain(args[1..].iter().cloned());
    Ok(Some(
        cmd.clone()
            .try_get_matches_from(argv)
            .unwrap_or_else(|e| e.exit()),
    ))
}

/// Turn config entries into `--flag[=value]` arguments, skipping anything the
/// command line or environment already set.
fn flags_from(
    cmd: &Command,
    table: &toml::Table,
    first: &ArgMatches,
) -> Result<Vec<OsString>, String> {
    let find = |long: &str| cmd.get_arguments().find(|a| a.get_long() == Some(long));
    let explicit = |id: &str| {
        matches!(
            first.value_source(id),
            Some(ValueSource::CommandLine | ValueSource::EnvVariable)
        )
    };
    let mut out = Vec::new();
    for (key, value) in table {
        let long = key.replace('_', "-");
        if NOT_CONFIGURABLE.contains(&long.as_str()) {
            return Err(format!(
                "`{key}` can't be set in the config file, only on the command line"
            ));
        }
        let arg = find(&long).ok_or_else(|| format!("unknown option `{key}`"))?;
        // `torrent` and `no-torrent` are two ends of one setting
        let opposite = match long.strip_prefix("no-") {
            Some(rest) => find(rest),
            None => find(&format!("no-{long}")),
        };
        if explicit(arg.get_id().as_str())
            || opposite.is_some_and(|o| explicit(o.get_id().as_str()))
        {
            continue;
        }
        match arg.get_action() {
            ArgAction::SetTrue => match value {
                toml::Value::Boolean(true) => out.push(format!("--{long}").into()),
                toml::Value::Boolean(false) => {
                    if let Some(o) = opposite.and_then(|o| o.get_long()) {
                        out.push(format!("--{o}").into());
                    }
                }
                _ => return Err(format!("`{key}` takes true or false")),
            },
            ArgAction::Append => {
                let items: Vec<&toml::Value> = match value {
                    toml::Value::Array(a) => a.iter().collect(),
                    v => vec![v],
                };
                for v in items {
                    out.push(format!("--{long}={}", scalar(key, v)?).into());
                }
            }
            ArgAction::Set => out.push(format!("--{long}={}", scalar(key, value)?).into()),
            _ => return Err(format!("`{key}` can't be set in the config file")),
        }
    }
    Ok(out)
}

fn scalar(key: &str, v: &toml::Value) -> Result<String, String> {
    match v {
        toml::Value::String(s) => Ok(expand_tilde(s)),
        toml::Value::Integer(i) => Ok(i.to_string()),
        toml::Value::Float(f) => Ok(f.to_string()),
        toml::Value::Boolean(b) => Ok(b.to_string()),
        _ => Err(format!("`{key}` needs a string or a number")),
    }
}

/// `~/Downloads` in a config file means the home directory, as in a shell.
fn expand_tilde(s: &str) -> String {
    let rest = s
        .strip_prefix("~/")
        .or_else(|| s.strip_prefix("~\\").filter(|_| cfg!(windows)));
    match (rest, dirs::home_dir()) {
        (Some(rest), Some(h)) => h.join(rest).to_string_lossy().into_owned(),
        _ if s == "~" => dirs::home_dir().map_or(s.into(), |h| h.to_string_lossy().into_owned()),
        _ => s.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(config: &str, argv: &[&str], env: &[(&str, &str)]) -> Result<Cli, String> {
        // value_source sees the real environment, so tests set and clear it
        for (k, v) in env {
            unsafe { std::env::set_var(k, v) };
        }
        let cmd = Cli::command();
        let args: Vec<OsString> = std::iter::once("ia")
            .chain(argv.iter().copied())
            .map(Into::into)
            .collect();
        let first = cmd
            .clone()
            .try_get_matches_from(&args)
            .map_err(|e| e.to_string())?;
        let table: toml::Table = toml::from_str(config).map_err(|e| e.to_string())?;
        let injected = flags_from(&cmd, &table, &first)?;
        let argv = std::iter::once(args[0].clone())
            .chain(injected)
            .chain(args[1..].iter().cloned());
        let m = cmd.try_get_matches_from(argv).map_err(|e| e.to_string())?;
        let mut cli = Cli::from_arg_matches(&m).map_err(|e| e.to_string())?;
        resolve_torrent(&mut cli, &m);
        for (k, _) in env {
            unsafe { std::env::remove_var(k) };
        }
        Ok(cli)
    }

    #[test]
    fn layering() {
        // one test, because the environment is process-wide
        assert!(
            run("", &["x"], &[]).unwrap().torrent,
            "torrent is the default"
        );
        assert!(!run("torrent = false", &["x"], &[]).unwrap().torrent);
        assert!(!run("no-torrent = true", &["x"], &[]).unwrap().torrent);
        assert!(
            run("torrent = false", &["-T", "x"], &[]).unwrap().torrent,
            "argv beats config"
        );
        assert!(!run("", &["--no-torrent", "x"], &[]).unwrap().torrent);
        assert!(
            run("", &["--no-torrent", "-T", "x"], &[]).unwrap().torrent,
            "last flag wins"
        );
        assert!(
            run("torrent = false", &["x"], &[("IA_TORRENT", "1")])
                .unwrap()
                .torrent,
            "env beats config"
        );
        assert!(!run("", &["x"], &[("IA_TORRENT", "0")]).unwrap().torrent);

        let c = run(
            "jobs = 8\ndir = \"~/dl\"\naria2-opt = [\"--a=1\", \"--b=2\"]",
            &["x"],
            &[],
        )
        .unwrap();
        assert_eq!(c.jobs, 8);
        assert!(c.dir.ends_with("dl") && c.dir.is_absolute());
        assert_eq!(c.aria2_opts, vec!["--a=1", "--b=2"]);
        assert_eq!(run("jobs = 8", &["-j", "2", "x"], &[]).unwrap().jobs, 2);
        assert_eq!(
            run("jobs = 8", &["x"], &[("IA_JOBS", "3")]).unwrap().jobs,
            3
        );
        assert_eq!(
            run("split_size = \"4M\"", &["x"], &[]).unwrap().split_size,
            "4M"
        );

        assert!(
            run("bogus = 1", &["x"], &[])
                .unwrap_err()
                .contains("unknown option")
        );
        assert!(
            run("all = true", &["x"], &[])
                .unwrap_err()
                .contains("command line")
        );
        assert!(
            run("torrent = 1", &["x"], &[])
                .unwrap_err()
                .contains("true or false")
        );
        assert!(run("jobs = 0", &["x"], &[]).is_err());
    }
}
