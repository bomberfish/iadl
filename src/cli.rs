use std::path::PathBuf;

use clap::{Parser, ValueEnum};

const AFTER_HELP: &str = "\
TARGETS:
  https://archive.org/download/ID/path/to/file   download that file
  https://archive.org/download/ID[/subdir/]      pick from the item (or subdir)
  https://archive.org/details/ID                 pick from the item
  ID                                             same as a details link
  ID/path/to/file                                same as a download link
  -                                              read targets from stdin, one per line

  Picking is interactive when stderr is a terminal and no selection flag
  (--all, --glob, --exclude, --format, --source) is given. Pass -i to open the
  picker anyway, with those flags as the initial selection.

LAYOUT:
  A single file named by a download link lands in DIR/<basename>. Anything
  picked from an item lands in DIR/<id>/<path> (or DIR/<path> with
  --no-item-dir). Existing files of the right size are skipped; partial files
  with a .aria2 control file are resumed.

CONFIG:
  Defaults for long options can go in ~/.config/iadl/config.toml, keyed by
  option name (torrent = false, jobs = 6, dir = '~/Downloads'). Command-line
  flags win over env vars, which win over the file.

EXIT STATUS:
  0 ok, 1 error, 2 usage, 3 some downloads failed, 4 nothing selected,
  130 interrupted

EXAMPLES:
  ia https://archive.org/details/some-item
  ia -a -f mp3 some-item -d ~/music
  ia -l some-item | awk -F'\\t' '$1 > 1e9 {print $4}' | ia -
  ia --no-torrent -g '*.iso' some-item
  ia -n some-item -a > list.txt && aria2c -i list.txt
  ia some-item -a -- --max-overall-download-limit=20M";

#[derive(Parser, Debug)]
#[command(
    name = "ia",
    version,
    about = "iadl - The Internet Archive Downloader",
    long_about = "iadl - The Internet Archive Downloader\n\n\
        Downloads from archive.org as fast as your link allows: asks the metadata API which \
        storage nodes hold the item and has aria2c pull from all of them at once, with \
        many connections per file and several files in parallel. Items with a torrent can be \
        fetched over BitTorrent instead, with IA's web seeds alongside the swarm.",
    after_long_help = AFTER_HELP,
    after_help = "See --help for target forms, layout, exit codes and examples."
)]
pub struct Cli {
    /// Download links, details links, identifiers, or identifier/path
    #[arg(value_name = "TARGET", required_unless_present = "completions")]
    pub targets: Vec<String>,

    // ---------------------------------------------------------------- output
    /// Output directory
    #[arg(
        short,
        long,
        env = "IA_DIR",
        default_value = ".",
        help_heading = "Output"
    )]
    pub dir: PathBuf,

    /// Put item files directly in DIR instead of DIR/<identifier>
    #[arg(long, help_heading = "Output")]
    pub no_item_dir: bool,

    /// Re-download files that already exist with the expected size
    #[arg(long, help_heading = "Output")]
    pub overwrite: bool,

    // ------------------------------------------------------------- selection
    /// Select every file in the item (non-interactive)
    #[arg(short, long, help_heading = "Selection")]
    pub all: bool,

    /// Select files whose path matches GLOB (repeatable, case-insensitive)
    #[arg(short, long = "glob", value_name = "GLOB", help_heading = "Selection")]
    pub globs: Vec<String>,

    /// Drop files whose path matches GLOB (repeatable, case-insensitive)
    #[arg(
        short,
        long = "exclude",
        value_name = "GLOB",
        help_heading = "Selection"
    )]
    pub excludes: Vec<String>,

    /// Select files whose IA format contains FMT, e.g. "mp3", "ISO Image" (repeatable)
    #[arg(short, long = "format", value_name = "FMT", help_heading = "Selection")]
    pub formats: Vec<String>,

    /// Select files by source (repeatable)
    #[arg(
        long = "source",
        value_enum,
        value_name = "SRC",
        help_heading = "Selection"
    )]
    pub sources: Vec<Source>,

    /// Open the picker even when selection flags are given (they preselect)
    #[arg(short, long, help_heading = "Selection")]
    pub interactive: bool,

    // -------------------------------------------------------------- transfer
    /// Connections per storage node, per file (16 is aria2's maximum)
    #[arg(short = 'x', long, env = "IA_CONNECTIONS", default_value_t = 16, value_name = "N",
          value_parser = clap::value_parser!(u32).range(1..=16), help_heading = "Transfer")]
    pub connections: u32,

    /// Files downloaded at the same time
    #[arg(short, long, env = "IA_JOBS", default_value_t = 4, value_name = "N",
          value_parser = clap::value_parser!(u32).range(1..), help_heading = "Transfer")]
    pub jobs: u32,

    /// Minimum piece size per connection (aria2 --min-split-size)
    #[arg(
        short = 'k',
        long,
        default_value = "1M",
        value_name = "SIZE",
        help_heading = "Transfer"
    )]
    pub split_size: String,

    /// How to choose storage nodes: use every working node at once, speed-test
    /// and use only the fastest, or let archive.org redirect
    #[arg(long, value_enum, env = "IA_NODES", default_value_t = NodeMode::All, help_heading = "Transfer")]
    pub nodes: NodeMode,

    /// Shorthand for --nodes all (the default; overrides IA_NODES)
    #[arg(short = 'b', long, help_heading = "Transfer")]
    pub all_nodes: bool,

    /// Only use the main storage nodes, not alternate locations like *.ca.archive.org
    #[arg(long, env = "IA_NO_ALTERNATES", value_parser = clap::builder::FalseyValueParser::new(), help_heading = "Transfer")]
    pub no_alternates: bool,

    /// Use this storage host instead of asking the metadata API (repeatable)
    #[arg(long = "node", value_name = "HOST", help_heading = "Transfer")]
    pub force_nodes: Vec<String>,

    /// Seconds to speed-test each node (--nodes fastest)
    #[arg(
        short = 't',
        long,
        default_value_t = 6.0,
        value_name = "SECS",
        help_heading = "Transfer"
    )]
    pub test_secs: f64,

    /// With --nodes fastest, skip the test (and use every node) below this selection size
    #[arg(long, default_value = "128M", value_name = "SIZE", value_parser = parse_size,
          help_heading = "Transfer")]
    pub speedtest_min: u64,

    /// Don't have aria2 check MD5 sums from the metadata after download
    #[arg(long, help_heading = "Transfer")]
    pub no_verify: bool,

    /// Attempts per file before giving up (0 = forever)
    #[arg(
        long,
        default_value_t = 10,
        value_name = "N",
        help_heading = "Transfer"
    )]
    pub max_tries: u32,

    // --------------------------------------------------------------- torrent
    /// Download over BitTorrent (with IA web seeds) where the item has a torrent.
    /// This is the default; the flag is kept for scripts and to override --no-torrent
    #[arg(
        short = 'T',
        long,
        env = "IA_TORRENT", value_parser = clap::builder::FalseyValueParser::new(),
        overrides_with = "no_torrent",
        help_heading = "Torrent"
    )]
    pub torrent: bool,

    /// Download straight from the storage nodes, never over BitTorrent
    #[arg(long, overrides_with = "torrent", help_heading = "Torrent")]
    pub no_torrent: bool,

    /// Keep seeding until this share ratio is reached (default: stop when done)
    #[arg(long, value_name = "RATIO", help_heading = "Torrent")]
    pub seed_ratio: Option<f64>,

    /// Accepted for compatibility; there are no hints left to silence
    #[arg(long, env = "IA_NO_HINTS", value_parser = clap::builder::FalseyValueParser::new(), hide = true)]
    pub no_hints: bool,

    // ------------------------------------------------------------------ auth
    /// Cookie header for restricted items, e.g. "logged-in-user=..; logged-in-sig=.."
    /// (default: read from the `ia` tool's ia.ini if present)
    #[arg(long, env = "IA_COOKIE", hide_env_values = true, help_heading = "Auth")]
    pub cookie: Option<String>,

    /// Don't send any credentials
    #[arg(long, help_heading = "Auth")]
    pub no_auth: bool,

    // ------------------------------------------------------------- scripting
    /// List files (TSV when stdout isn't a terminal: size, format, source, id/path) and exit
    #[arg(short, long, help_heading = "Scripting")]
    pub list: bool,

    /// Resolve everything, print an aria2 input file (or JSON) to stdout, don't download
    #[arg(short = 'n', long, help_heading = "Scripting")]
    pub dry_run: bool,

    /// Use JSON for --list and --dry-run output
    #[arg(long, help_heading = "Scripting")]
    pub json: bool,

    /// Progress display. json writes NDJSON events to stdout; aria2 hands the
    /// terminal to aria2c itself
    #[arg(long, value_enum, env = "IA_PROGRESS", default_value_t = ProgressMode::Auto, help_heading = "Scripting")]
    pub progress: ProgressMode,

    /// Seconds between progress reports that stay in the scrollback (0 = off)
    #[arg(
        long,
        env = "IA_SUMMARY_INTERVAL",
        default_value_t = 60,
        value_name = "SECS",
        help_heading = "Scripting"
    )]
    pub summary_interval: u64,

    /// Only print errors
    #[arg(short, long, help_heading = "Scripting")]
    pub quiet: bool,

    /// When to use color
    #[arg(long, value_enum, default_value_t = ColorWhen::Auto, help_heading = "Scripting")]
    pub color: ColorWhen,

    /// Print a shell completion script and exit
    #[arg(long, value_enum, value_name = "SHELL", help_heading = "Scripting")]
    pub completions: Option<clap_complete::Shell>,

    // ---------------------------------------------------------------- config
    /// Config file with defaults for long options
    /// [default: $XDG_CONFIG_HOME/iadl/config.toml or ~/.config/iadl/config.toml]
    #[arg(
        long,
        env = "IADL_CONFIG",
        value_name = "PATH",
        help_heading = "Config"
    )]
    pub config: Option<PathBuf>,

    /// Ignore the config file
    #[arg(long, help_heading = "Config")]
    pub no_config: bool,

    // ----------------------------------------------------------------- aria2
    /// aria2c binary
    #[arg(
        long,
        env = "IA_ARIA2C",
        default_value = "aria2c",
        value_name = "PATH",
        help_heading = "aria2"
    )]
    pub aria2c: PathBuf,

    /// Extra option for aria2c, e.g. --aria2-opt=--max-overall-download-limit=10M (repeatable;
    /// anything after a bare -- is passed through too)
    #[arg(
        long = "aria2-opt",
        value_name = "OPT",
        allow_hyphen_values = true,
        help_heading = "aria2"
    )]
    pub aria2_opts: Vec<String>,

    #[arg(last = true, hide = true)]
    pub aria2_args: Vec<String>,
}

impl Cli {
    pub fn node_mode(&self) -> NodeMode {
        if self.all_nodes {
            NodeMode::All
        } else {
            self.nodes
        }
    }

    /// Any flag that describes a selection on its own.
    pub fn has_selection_flags(&self) -> bool {
        self.all
            || !self.globs.is_empty()
            || !self.excludes.is_empty()
            || !self.formats.is_empty()
            || !self.sources.is_empty()
    }
}

fn parse_size(s: &str) -> Result<u64, String> {
    parse_size::Config::new()
        .with_binary()
        .parse_size(s)
        .map_err(|e| e.to_string())
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum Source {
    Original,
    Derivative,
    Metadata,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Original => "original",
            Source::Derivative => "derivative",
            Source::Metadata => "metadata",
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum NodeMode {
    Fastest,
    All,
    Redirect,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum ProgressMode {
    Auto,
    Bars,
    Plain,
    Json,
    None,
    Aria2,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum ColorWhen {
    Auto,
    Always,
    Never,
}
